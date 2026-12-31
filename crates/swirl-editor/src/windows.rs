//! Win32 editor with D3D12 presentation and software fallback.
use crate::{EditorApp, ui};
use egui::{ViewportCommand, ViewportEvent, ViewportId};
use egui_winit::{State, accesskit_winit};
use std::{error::Error, num::NonZeroU32, sync::Arc, time::Instant};
use swirl_daemon::egui_shm::SoftwarePainter;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};

type Failure = Box<dyn Error>;

enum Wake {
    Repaint(Instant),
    Accessibility(accesskit_winit::Event),
}

impl From<accesskit_winit::Event> for Wake {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::Accessibility(event)
    }
}

struct EditorWindow {
    app: EditorApp,
    context: egui::Context,
    input: State,
    painter: SoftwarePainter,
    gpu: Option<swirl_windows::gpu::Gpu>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    window: Arc<Window>,
    close_requested: bool,
}

/// Size the hidden window after Win32 has chosen its monitor and DPI. Account
/// for the actual non-client frame rather than estimating title-bar height.
fn center_on_work_area(window: &Window, event_loop: &ActiveEventLoop) {
    let Some(monitor) = window
        .current_monitor()
        .or_else(|| event_loop.primary_monitor())
    else {
        return;
    };
    let origin = monitor.position();
    let area = swirl_windows::editor::work_area(origin.x, origin.y).unwrap_or_else(|| {
        swirl_windows::editor::WorkArea {
            x: origin.x,
            y: origin.y,
            width: monitor.size().width,
            height: monitor.size().height,
        }
    });
    let scale = window.scale_factor();
    let outer = window.outer_size();
    let inner = window.inner_size();
    let gutter = LogicalSize::new(32.0, 32.0).to_physical::<u32>(scale);
    let saved = ovenling_ui::saved_size("Swirl").unwrap_or(egui::vec2(1440., 1024.));
    let preferred = LogicalSize::new(f64::from(saved.x.max(860.)), f64::from(saved.y.max(600.)))
        .to_physical::<u32>(scale);
    let width = area
        .width
        .saturating_sub(outer.width.saturating_sub(inner.width))
        .saturating_sub(gutter.width);
    let height = area
        .height
        .saturating_sub(outer.height.saturating_sub(inner.height))
        .saturating_sub(gutter.height);
    let size = PhysicalSize::new(
        width.clamp(1, preferred.width),
        height.clamp(1, preferred.height),
    );
    let logical = size.to_logical::<f64>(scale);
    window.set_min_inner_size(Some(LogicalSize::new(
        logical.width.min(860.0),
        logical.height.min(600.0),
    )));
    let _ = window.request_inner_size(size);
    let frame = window.outer_size();
    window.set_outer_position(PhysicalPosition::new(
        f64::from(area.x) + f64::from(area.width.saturating_sub(frame.width)) / 2.0,
        f64::from(area.y) + f64::from(area.height.saturating_sub(frame.height)) / 2.0,
    ));
}

impl EditorWindow {
    fn open(event_loop: &ActiveEventLoop, proxy: EventLoopProxy<Wake>) -> Result<Self, Failure> {
        let context = egui::Context::default();
        let options = egui::ViewportBuilder::default()
            .with_title("Swirl Menu Editor")
            .with_inner_size([860.0, 600.0])
            .with_icon(ui::window_icon())
            .with_visible(false);
        let window = Arc::new(egui_winit::create_window(&context, event_loop, &options)?);
        center_on_work_area(&window, event_loop);
        let display = softbuffer::Context::new(window.clone())?;
        let surface = softbuffer::Surface::new(&display, window.clone())?;
        #[allow(clippy::cast_possible_truncation)]
        let scale = window.scale_factor() as f32;
        let mut input = State::new(
            context.clone(),
            ViewportId::ROOT,
            event_loop,
            Some(scale),
            window.theme(),
            Some(8192),
        );
        // AccessKit must attach before Windows sees the first visible frame.
        input.init_accesskit(event_loop, &window, proxy.clone());
        context.set_request_repaint_callback(move |request| {
            if let Some(when) = Instant::now().checked_add(request.delay) {
                let _ = proxy.send_event(Wake::Repaint(when));
            }
        });
        let app = EditorApp::open_windows(&context);
        let gpu = swirl_windows::gpu::Gpu::editor(window.clone());
        window.set_visible(true);
        window.request_redraw();
        Ok(Self {
            window,
            input,
            app,
            context,
            surface,
            painter: SoftwarePainter::default(),
            gpu,
            close_requested: false,
        })
    }

    fn draw(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Failure> {
        let size = self.window.inner_size();
        let Some((width, height)) = NonZeroU32::new(size.width).zip(NonZeroU32::new(size.height))
        else {
            return Ok(());
        };
        let viewport = self
            .input
            .egui_input_mut()
            .viewports
            .entry(ViewportId::ROOT)
            .or_default();
        egui_winit::update_viewport_info(viewport, &self.context, &self.window, false);
        let closing = std::mem::take(&mut self.close_requested);
        if closing {
            viewport.events.push(ViewportEvent::Close);
        }
        let input = self.input.take_egui_input(&self.window);
        let output = self.context.run(input, |ctx| self.app.frame_ui(ctx));
        self.input
            .handle_platform_output(&self.window, output.platform_output);
        if let Some(root) = output.viewport_output.get(&ViewportId::ROOT) {
            let mut close = closing;
            for command in &root.commands {
                match command {
                    ViewportCommand::Close => close = true,
                    ViewportCommand::CancelClose => close = false,
                    ViewportCommand::Title(title) => self.window.set_title(title),
                    _ => {}
                }
            }
            if close {
                event_loop.exit();
                return Ok(());
            }
        }
        let primitives = self
            .context
            .tessellate(output.shapes, output.pixels_per_point);
        if let Some(gpu) = &mut self.gpu {
            if gpu.paint(
                [size.width, size.height],
                output.pixels_per_point,
                &primitives,
                &output.textures_delta,
            ) {
                self.painter.remember(&output.textures_delta)?;
                return Ok(());
            }
            self.gpu = None;
        }
        self.surface.resize(width, height)?;
        let mut buffer = self.surface.buffer_mut()?;
        buffer.fill(0);
        self.painter.paint(
            bytemuck::cast_slice_mut(&mut buffer),
            [size.width as usize, size.height as usize],
            output.pixels_per_point,
            &primitives,
            &output.textures_delta,
        )?;
        buffer.present()?;
        Ok(())
    }
}

struct Host {
    proxy: EventLoopProxy<Wake>,
    editor: Option<EditorWindow>,
    deadline: Option<Instant>,
    failure: Option<Failure>,
}

impl ApplicationHandler<Wake> for Host {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.editor.is_none() {
            match EditorWindow::open(event_loop, self.proxy.clone()) {
                Ok(editor) => self.editor = Some(editor),
                Err(error) => {
                    self.failure = Some(error);
                    event_loop.exit();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(editor) = self.editor.as_mut().filter(|e| e.window.id() == id) else {
            return;
        };
        match event {
            WindowEvent::RedrawRequested => {
                self.deadline = None;
                if let Err(error) = editor.draw(event_loop) {
                    self.failure = Some(error);
                    event_loop.exit();
                }
            }
            WindowEvent::Destroyed => event_loop.exit(),
            _ => {
                if matches!(event, WindowEvent::CloseRequested) {
                    editor.close_requested = true;
                    if editor.window.is_minimized() == Some(true) {
                        editor.window.set_minimized(false);
                    }
                }
                if editor.input.on_window_event(&editor.window, &event).repaint {
                    editor.window.request_redraw();
                }
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Wake) {
        match event {
            Wake::Repaint(request) => {
                self.deadline = Some(
                    self.deadline
                        .map_or(request, |current| current.min(request)),
                );
            }
            Wake::Accessibility(event) => {
                use accesskit_winit::WindowEvent as Access;
                let Some(editor) = self
                    .editor
                    .as_mut()
                    .filter(|e| e.window.id() == event.window_id)
                else {
                    return;
                };
                match event.window_event {
                    Access::InitialTreeRequested => editor.context.enable_accesskit(),
                    Access::ActionRequested(action) => {
                        editor.input.on_accesskit_action_request(action);
                    }
                    Access::AccessibilityDeactivated => editor.context.disable_accesskit(),
                }
                editor.window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Stay asleep until an actual input event, animation deadline or a
        // background icon/application catalog update wakes the event loop.
        event_loop.set_control_flow(ControlFlow::Wait);
        if let (Some(editor), Some(when)) = (&self.editor, self.deadline) {
            if when <= Instant::now() {
                self.deadline = None;
                editor.window.request_redraw();
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(when));
            }
        }
    }
}

/// Runs the editor independently of the resident menu process.
///
/// # Errors
/// Returns errors from window creation, the event loop or the framebuffer.
pub fn run() -> Result<(), Box<dyn Error>> {
    let event_loop = EventLoop::<Wake>::with_user_event().build()?;
    let mut host = Host {
        proxy: event_loop.create_proxy(),
        editor: None,
        deadline: None,
        failure: None,
    };
    event_loop.run_app(&mut host)?;
    host.failure.map_or(Ok(()), Err)
}
