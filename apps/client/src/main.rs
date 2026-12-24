// remotekvm-client
//
// Native desktop application for RemoteKVM SaaS.
//
// Stack: winit + wgpu + egui
//
// UI Flow:
//   1. Login screen (Anchras via browser)
//   2. Dashboard (list of machines with online status)
//   3. Connection view (video stream + input capture)

use anyhow::Result;
use egui_wgpu::ScreenDescriptor;
use std::time::{Duration, Instant};
use winit::{
    event::Event,
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};

mod app;
mod auth;
mod config;
mod keyframe;
mod media;
mod render;
mod server_client;
mod signaling;

use app::App;
use auth::deep_link_args;
use config::Config;

#[tokio::main]
async fn main() -> Result<()> {
    // Media Foundation can run on any Tokio worker. Hold an implicit MTA
    // for the process without changing the GUI thread's apartment model.
    #[cfg(windows)]
    let _mta = unsafe {
        ::windows::core::Owned::new(::windows::Win32::System::Com::CoIncrementMTAUsage()?)
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,remotekvm_client=debug".into()),
        )
        .init();

    tracing::info!("remotekvm-client starting");

    let app_config = Config::from_env()?;
    let rt_handle = tokio::runtime::Handle::current();

    let event_loop = EventLoopBuilder::<RepaintRequest>::with_user_event().build()?;
    let window = std::sync::Arc::new(
        WindowBuilder::new()
            .with_title("RemoteKVM")
            .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 800.0))
            .build(&event_loop)?,
    );

    // Initialize wgpu
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });

    let surface = instance.create_surface(window.clone())?;

    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
    }))
    .ok_or_else(|| anyhow::anyhow!("No suitable GPU adapter found"))?;

    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            label: Some("Device"),
        },
        None,
    ))?;

    let surface_caps = surface.get_capabilities(&adapter);
    let surface_format = surface_caps
        .formats
        .iter()
        .copied()
        .find(|f| f.is_srgb())
        .unwrap_or(surface_caps.formats[0]);

    let mut config = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format: surface_format,
        width: window.inner_size().width,
        height: window.inner_size().height,
        present_mode: surface_caps.present_modes[0],
        alpha_mode: surface_caps.alpha_modes[0],
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    };
    surface.configure(&device, &config);

    // Initialize egui
    let egui_context = egui::Context::default();
    // Repaints requested by other tasks, such as for a new video frame, have to
    // wake the event loop.
    let repaint_proxy = std::sync::Mutex::new(event_loop.create_proxy());
    egui_context.set_request_repaint_callback(move |info| {
        let now = Instant::now();
        let _ = repaint_proxy.lock().unwrap().send_event(RepaintRequest {
            made: now,
            due: now.checked_add(info.delay),
        });
    });
    let mut egui_state = egui_winit::State::new(
        egui_context.clone(),
        egui::ViewportId::default(),
        &*window,
        None,
        None,
    );

    let mut renderer = egui_wgpu::Renderer::new(&device, surface_format, None, 1);

    // Initialize app state
    let mut app = App::new(
        app_config.server_url.clone(),
        app_config.api_url.clone(),
        app_config.ws_url.clone(),
        app_config.use_deep_link_auth,
        rt_handle,
    );
    for url in deep_link_args(std::env::args().skip(1)) {
        app.handle_deep_link_url(&url);
    }

    // When egui wants the next frame. `None` waits for window events, so an
    // idle login screen or dashboard costs no CPU or GPU time.
    let mut next_repaint = Some(Instant::now());
    let mut last_repaint = Instant::now();

    // Event loop
    event_loop.run(move |event, window_target| {
        match event {
            Event::WindowEvent { event, .. } => {
                // Feed the event to egui for input handling. We still act on
                // Resized / CloseRequested / RedrawRequested below regardless of
                // whether egui consumed it.
                let response = egui_state.on_window_event(&window, &event);
                // egui also answers `repaint` to RedrawRequested itself.
                if response.repaint && !matches!(event, winit::event::WindowEvent::RedrawRequested)
                {
                    window.request_redraw();
                }

                match event {
                    winit::event::WindowEvent::Resized(new_size)
                        if new_size.width > 0 && new_size.height > 0 =>
                    {
                        config.width = new_size.width;
                        config.height = new_size.height;
                        surface.configure(&device, &config);
                    }
                    winit::event::WindowEvent::CloseRequested => {
                        window_target.exit();
                    }
                    winit::event::WindowEvent::RedrawRequested => {
                        last_repaint = Instant::now();
                        let delay = render_frame(
                            &window,
                            &surface,
                            &device,
                            &queue,
                            &config,
                            &egui_context,
                            &mut egui_state,
                            &mut renderer,
                            &mut app,
                        );
                        next_repaint = Instant::now().checked_add(delay);
                    }
                    _ => {}
                }
            }
            // A request made before the last repaint has been served by it.
            Event::UserEvent(request) if request.made >= last_repaint => {
                next_repaint = match (next_repaint, request.due) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            Event::AboutToWait => {
                if next_repaint.is_some_and(|at| at <= Instant::now()) {
                    next_repaint = None;
                    window.request_redraw();
                }
                window_target.set_control_flow(match next_repaint {
                    Some(at) => ControlFlow::WaitUntil(at),
                    None => ControlFlow::Wait,
                });
            }
            _ => {}
        }
    })?;

    Ok(())
}

/// Sent to the event loop when something asks egui for a repaint.
#[derive(Debug)]
struct RepaintRequest {
    made: Instant,
    due: Option<Instant>,
}

/// Run egui for one frame and present it via wgpu. Returns how long egui can
/// wait for the next frame if no window event arrives first.
#[allow(clippy::too_many_arguments)]
fn render_frame(
    window: &std::sync::Arc<winit::window::Window>,
    surface: &wgpu::Surface,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    config: &wgpu::SurfaceConfiguration,
    egui_context: &egui::Context,
    egui_state: &mut egui_winit::State,
    renderer: &mut egui_wgpu::Renderer,
    app: &mut App,
) -> Duration {
    let raw_input = egui_state.take_egui_input(window);
    let egui_output = egui_context.run(raw_input, |ctx| {
        app.ui(ctx);
    });

    let repaint_delay = egui_output
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(Duration::ZERO, |viewport| viewport.repaint_delay);

    egui_state.handle_platform_output(window, egui_output.platform_output);

    let clipped_primitives =
        egui_context.tessellate(egui_output.shapes, egui_output.pixels_per_point);

    let screen_descriptor = ScreenDescriptor {
        size_in_pixels: [config.width, config.height],
        pixels_per_point: egui_output.pixels_per_point,
    };

    let frame = match surface.get_current_texture() {
        Ok(frame) => frame,
        Err(_) => {
            surface.configure(device, config);
            surface
                .get_current_texture()
                .expect("Failed to acquire next surface texture!")
        }
    };

    let view = frame
        .texture
        .create_view(&wgpu::TextureViewDescriptor::default());

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Render Encoder"),
    });

    // egui-wgpu requires uploading buffers/textures before the render pass.
    for (id, image_delta) in &egui_output.textures_delta.set {
        renderer.update_texture(device, queue, *id, image_delta);
    }
    renderer.update_buffers(
        device,
        queue,
        &mut encoder,
        &clipped_primitives,
        &screen_descriptor,
    );

    {
        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("egui_render_pass"),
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

        renderer.render(&mut render_pass, &clipped_primitives, &screen_descriptor);
    }

    for id in &egui_output.textures_delta.free {
        renderer.free_texture(id);
    }

    queue.submit(std::iter::once(encoder.finish()));
    frame.present();
    repaint_delay
}
