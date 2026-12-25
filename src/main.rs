use std::{
    collections::HashMap,
    num::NonZero,
    os::raw,
    sync::Arc,
};

use egui_wgpu::wgpu;
use egui_winit::winit::{
    self,
    application::ApplicationHandler,
    error::EventLoopError,
    event::WindowEvent,
    event_loop::{
        EventLoop,
        EventLoopProxy,
    },
    window::WindowId,
};
use pollster::FutureExt;
use tracing::Level;
use tracing_subscriber::{
    Layer,
    filter::Targets,
    fmt,
    layer::SubscriberExt,
};

#[derive(thiserror::Error, Debug)]
enum Error {
    #[error("Failed to initialize Tracing")]
    TracingInit(#[from] tracing::dispatcher::SetGlobalDefaultError),

    #[error("Winit encountered a critical error")]
    WinitEventLoop(#[from] winit::error::EventLoopError),

    #[error("Failed to create Window")]
    WindowCreation(winit::error::OsError),

    #[error("Failed to update wgpu state")]
    Wgpu(egui_wgpu::WgpuError),
}

enum AppEvent {
    ThrowError(Error),
}

fn main() -> Result<(), Error> {
    let stdout_logger = fmt::layer();

    let registry = tracing_subscriber::registry().with(
        // Filters for cmdline logging
        stdout_logger.with_filter(
            Targets::default()
                .with_target("arscan", Level::DEBUG)
                .with_default(Level::INFO),
        ),
    );
    tracing::subscriber::set_global_default(registry)?;

    tracing::info!("Hello World!");

    let event_loop = EventLoop::with_user_event().build()?;
    event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);

    let mut app = App::new(&event_loop);
    event_loop.run_app(&mut app)?;

    if let Some(error) = app.thrown_error {
        Err(error)
    } else {
        Ok(())
    }
}

struct Viewport {
    window: Arc<winit::window::Window>,
    info:   egui::ViewportInfo,
    state:  egui_winit::State,
}

struct App {
    egui_ctx:     egui::Context,
    painter:      egui_wgpu::winit::Painter,
    thrown_error: Option<Error>,

    event_proxy: EventLoopProxy<AppEvent>,
    app_start:   std::time::Instant,

    //viewport_map: egui::ViewportIdMap<Arc<winit::window::Window>>,
    viewport_map: HashMap<WindowId, egui::ViewportId>,
    viewports:    egui::ViewportIdMap<Viewport>,

    resized_viewport: Option<egui::ViewportId>,
}

impl App {
    pub fn new(event_loop: &EventLoop<AppEvent>) -> Self {
        let egui_ctx = egui::Context::default();
        let painter = egui_wgpu::winit::Painter::new(
            egui_ctx.clone(),
            egui_wgpu::WgpuConfiguration::default()
                .with_surface_config(egui_wgpu::SurfaceConfig::HIGH_THROUGHPUT),
            false,
            egui_wgpu::RendererOptions::default(),
        )
        .block_on();

        Self {
            egui_ctx,
            painter,
            event_proxy: event_loop.create_proxy(),
            thrown_error: None,
            viewport_map: HashMap::default(),
            viewports: egui::ViewportIdMap::default(),
            resized_viewport: None,
            app_start: std::time::Instant::now(),
        }
    }

    fn close(&mut self) {}

    fn draw_ui(
        &mut self,
        viewport_id: egui::ViewportId,
        event_loop: &winit::event_loop::ActiveEventLoop,
    ) {
        let (mut raw_input, is_visible) = {
            let Some(viewport) = self.viewports.get_mut(&viewport_id) else {
                tracing::warn!("WindowId missing Window reference");
                return;
            };

            egui_winit::update_viewport_info(
                &mut viewport.info,
                &self.egui_ctx,
                &viewport.window,
                false,
            );

            let raw_input = viewport.state.take_egui_input(&viewport.window);

            let is_visible = viewport.info.visible().unwrap_or(true);
            if is_visible {
                match self
                    .painter
                    .set_window(egui::ViewportId::ROOT, Some(viewport.window.clone()))
                    .block_on()
                {
                    Ok(()) => (),
                    Err(wgpu_error) => {
                        _ = self
                            .event_proxy
                            .send_event(AppEvent::ThrowError(Error::Wgpu(wgpu_error)));
                        return;
                    },
                }
            }

            (raw_input, is_visible)
        };
        raw_input.time = Some(self.app_start.elapsed().as_secs_f64());
        raw_input.viewports = self
            .viewports
            .iter()
            .map(|(&id, viewport)| (id, viewport.info.clone()))
            .collect();

        let full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            ui.label("Hello World!");
        });

        let egui::FullOutput {
            platform_output,
            mut textures_delta,
            shapes,
            pixels_per_point,
            viewport_output: _,
        } = full_output;

        let Some(Viewport {
            window,
            state,
            info,
        }) = self.viewports.get_mut(&viewport_id)
        else {
            return;
        };
        info.events.clear();

        state.handle_platform_output_with_event_loop(window, event_loop, platform_output);

        if is_visible {
            let clipped_prims = self.egui_ctx.tessellate(shapes, pixels_per_point);

            let clear_color = self.egui_ctx.global_style().visuals.window_fill();

            self.painter.paint_and_update_textures(
                viewport_id,
                pixels_per_point,
                clear_color.to_normalized_gamma_f32(),
                &clipped_prims,
                &mut textures_delta,
                vec![], // TODO: Screenshots
                window,
            );
        }

        // TODO: Handle viewport outputs (Prune, Modify, Create)
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
    ) {
        if !self.viewports.contains_key(&egui::ViewportId::ROOT) {
            let window = match egui_winit::create_window(
                &self.egui_ctx,
                event_loop,
                &egui::ViewportBuilder::default()
                    .with_inner_size([640., 480.])
                    .with_title("Arscan"),
            ) {
                Ok(window) => Arc::new(window),
                Err(os_error) => {
                    _ = self
                        .event_proxy
                        .send_event(AppEvent::ThrowError(Error::WindowCreation(os_error)));
                    return;
                },
            };

            let window_id = window.id();

            match self
                .painter
                .set_window(egui::ViewportId::ROOT, Some(window.clone()))
                .block_on()
            {
                Ok(()) => (),
                Err(wgpu_error) => {
                    _ = self
                        .event_proxy
                        .send_event(AppEvent::ThrowError(Error::Wgpu(wgpu_error)));
                    return;
                },
            }

            let mut viewport_info = egui::ViewportInfo::default();
            egui_winit::update_viewport_info(&mut viewport_info, &self.egui_ctx, &window, true);

            self.viewport_map.insert(window_id, egui::ViewportId::ROOT);
            self.viewports.insert(egui::ViewportId::ROOT, Viewport {
                state: egui_winit::State::new(
                    self.egui_ctx.clone(),
                    egui::ViewportId::ROOT,
                    event_loop,
                    Some(window.scale_factor() as f32),
                    event_loop.system_theme(),
                    self.painter.max_texture_side(),
                ),
                info: viewport_info,
                window,
            });
        }
    }

    fn window_event(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        tracing::trace!(?window_id, ?event, "Recieved event for window");

        let viewport_id = self.viewport_map.get(&window_id).copied();

        if !matches!(event, WindowEvent::Resized(_))
            && let Some(id) = viewport_id
            && self.resized_viewport == viewport_id
        {
            self.resized_viewport = None;
            self.painter.on_window_resize_state_change(id, false);
        }

        match event {
            WindowEvent::CloseRequested => {
                _ = self.viewport_map.remove(&window_id);

                if let Some(viewport_id) = viewport_id {
                    _ = self.viewports.remove(&viewport_id);

                    match self.painter.set_window(viewport_id, None).block_on() {
                        Ok(()) => (),
                        Err(wgpu_error) => {
                            _ = self
                                .event_proxy
                                .send_event(AppEvent::ThrowError(Error::Wgpu(wgpu_error)));
                            return;
                        },
                    }

                    if viewport_id == egui::ViewportId::ROOT {
                        self.close();
                        event_loop.exit();
                    }
                } else {
                    tracing::warn!("Untracked WindowId Requested Close");
                }
            },
            WindowEvent::RedrawRequested => {
                let Some(viewport_id) = viewport_id else {
                    tracing::warn!("Untracked WindowId Requested Redraw");
                    return;
                };
                let Some(viewport) = self.viewports.get(&viewport_id) else {
                    tracing::warn!("WindowId missing Window reference");
                    return;
                };

                match self
                    .painter
                    .set_window(viewport_id, Some(viewport.window.clone()))
                    .block_on()
                {
                    Ok(()) => (),
                    Err(wgpu_error) => {
                        _ = self
                            .event_proxy
                            .send_event(AppEvent::ThrowError(Error::Wgpu(wgpu_error)));
                        return;
                    },
                }
                self.painter.set_present_with_transaction(viewport_id, true);

                self.draw_ui(viewport_id, event_loop);
            },
            WindowEvent::Resized(physical_size) => {
                let updated_size = viewport_id
                    .and_then(|id| self.viewports.get(&id))
                    .map_or(physical_size, |window| {
                        egui_wgpu::winit::surface_size(window.window.as_ref())
                    });

                if let Some(viewport_id) = viewport_id
                    && let (Some(width), Some(height)) = (
                        NonZero::new(updated_size.width),
                        NonZero::new(updated_size.height),
                    )
                {
                    if self.resized_viewport != Some(viewport_id) {
                        self.resized_viewport = Some(viewport_id);
                        self.painter
                            .on_window_resize_state_change(viewport_id, true);
                    }

                    self.painter.on_window_resized(viewport_id, width, height);
                }
            },
            _ => (),
        }
    }

    fn user_event(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        event: AppEvent,
    ) {
        match event {
            AppEvent::ThrowError(error) => {
                self.thrown_error = Some(error);
                event_loop.exit();
            },
        }
    }
}
