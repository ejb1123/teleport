//! Additional independently decoded remote monitors on local fullscreen displays.
use super::*;
use std::{ptr::NonNull, sync::Arc};
#[path = "display_layout.rs"]
mod layout;
pub(super) use layout::Layout;

struct Texture(NonNull<sdl2::sys::SDL_Texture>);
impl Drop for Texture {
    fn drop(&mut self) {
        unsafe { sdl2::sys::SDL_DestroyTexture(self.0.as_ptr()) }
    }
}

struct Screen {
    // Textures and Metal views must be destroyed before the SDL renderer/window.
    texture: Option<Texture>,
    presenter: Option<crate::hdr_present::HdrPresenter>,
    #[cfg(target_os = "linux")]
    zero_copy: Option<ZeroCopy>,
    canvas: sdl2::render::Canvas<sdl2::video::Window>,
    local: i32,
    local_name: String,
    remote: usize,
    desktop: Option<Desktop>,
    chrome: crate::fullscreen::Chrome,
    wheel: crate::scroll::Scroller,
    scroll_queue: ScrollQueue,
    pipeline: Option<media::Pipeline>,
    worker: Option<Network>,
    image: Option<media::LatestImage>,
    stats: Arc<crate::stats::StreamStats>,
    frame: Option<media::Image>,
    size: (u32, u32),
    ready: bool,
    dirty: bool,
    error: Option<String>,
    startup: Startup,
    pointer: Option<(i32, i32)>,
    buttons: u32,
}

pub(super) struct Displays<'a> {
    layout: &'a mut Layout,
    rebuild: Option<Instant>,
    host_changed: bool,
    screens: Vec<Screen>,
    remote: moq_net::broadcast::Consumer,
    options: Options,
    /// The session codec; auxiliary monitors are encoded with it too.
    codec: protocol::VideoCodec,
    /// The host takes back/forward (`Desktop::extra_mouse_buttons`).
    extra_mouse_buttons: bool,
    /// The host takes `Event::ScrollSmooth` (`Desktop::smooth_scroll`).
    smooth_scroll: bool,
    events: mpsc::Sender<Event>,
}

impl<'a> Displays<'a> {
    /// `desktop` is the session's (its codec is the one in use).
    pub fn new(
        remote: moq_net::broadcast::Consumer,
        options: &Options,
        desktop: &Desktop,
        events: mpsc::Sender<Event>,
        layout: &'a mut Layout,
    ) -> Self {
        Self {
            layout,
            rebuild: None,
            host_changed: false,
            screens: Vec::new(),
            remote,
            options: options.clone(),
            codec: desktop.codec,
            extra_mouse_buttons: desktop.extra_mouse_buttons,
            smooth_scroll: desktop.smooth_scroll,
            events,
        }
    }
    pub fn set_pixel_perfect(&mut self, enabled: bool) {
        self.options.pixel_perfect = enabled;
        for screen in &mut self.screens {
            screen.chrome.pixel_perfect = enabled;
            screen.dirty = true;
        }
    }

    pub fn active(&self) -> bool {
        !self.screens.is_empty()
    }
    pub fn wanted(&self) -> bool {
        self.layout.all
    }

    pub fn reconnect(
        &mut self,
        video: &sdl2::VideoSubsystem,
        primary: &mut sdl2::video::Window,
    ) -> Result<()> {
        let names = layout::local_names(video)?;
        let local = names
            .iter()
            .find(|(_, name)| self.layout.primary_local.as_ref() == Some(name))
            .map(|(i, _)| *i)
            .unwrap_or(primary.display_index().map_err(anyhow::Error::msg)?);
        crate::fullscreen::enter(primary, video, local)?;
        // Let any saved primary monitor request receive its acknowledgement
        // before assigning the remaining local displays.
        self.schedule();
        Ok(())
    }

    pub fn remember_primary(&mut self, desktop: &Desktop) {
        self.layout
            .remember(None, &desktop.monitors, desktop.active_monitor);
    }

    pub fn remote_change(&mut self, old: &Desktop, next: &Desktop) {
        let changed = old
            .monitors
            .iter()
            .map(|m| (&m.name, m.virtual_display))
            .ne(next.monitors.iter().map(|m| (&m.name, m.virtual_display)));
        if changed || self.host_changed || old.active_monitor != next.active_monitor {
            self.host_changed = false;
            self.schedule();
        }
    }

    fn schedule(&mut self) {
        if self.wanted() {
            self.close_screens();
            self.rebuild = Some(Instant::now() + Duration::from_millis(500));
        }
    }

    pub fn rebuild_if_due(
        &mut self,
        video: &sdl2::VideoSubsystem,
        primary: &sdl2::video::Window,
        desktop: &Desktop,
        runtime: &Runtime,
    ) -> Result<()> {
        if self.rebuild.is_some_and(|when| Instant::now() >= when) {
            self.rebuild = None;
            let local = primary.display_index().map_err(anyhow::Error::msg)?;
            self.start(video, local, desktop, runtime)?;
        }
        Ok(())
    }
    pub fn owns_keyboard_focus(&self, primary: &sdl2::video::Window) -> bool {
        self.focused_window(primary).is_some()
    }
    pub fn focused_window(&self, primary: &sdl2::video::Window) -> Option<sdl2::video::Window> {
        let focus = unsafe { sdl2::sys::SDL_GetKeyboardFocus() };
        std::iter::once(primary)
            .chain(self.screens.iter().map(|s| s.canvas.window()))
            .find(|window| window.raw() == focus)
            .cloned()
    }

    /// SDL keeps drag events attached to the window where the press began.
    /// Route their out-of-window coordinates to the sibling under the pointer,
    /// retaining capture so the eventual button release cannot be lost.
    pub fn route_pointer(&self, event: &mut SdlEvent, primary: &sdl2::video::Window) {
        if !self.active() {
            return;
        }
        let (window_id, x, y) = match event {
            SdlEvent::MouseMotion {
                window_id, x, y, ..
            }
            | SdlEvent::MouseButtonDown {
                window_id, x, y, ..
            }
            | SdlEvent::MouseButtonUp {
                window_id, x, y, ..
            } => (window_id, x, y),
            _ => return,
        };
        let windows: Vec<_> = std::iter::once(primary)
            .chain(self.screens.iter().map(|s| s.canvas.window()))
            .map(|w| {
                let (x, y) = w.position();
                let (width, height) = w.size();
                (w.id(), Rect::new(x, y, width, height))
            })
            .collect();
        if let Some((id, point)) = crate::fullscreen::route_pointer(&windows, *window_id, (*x, *y))
        {
            *window_id = id;
            (*x, *y) = point;
        }
    }
    pub fn stopped(&mut self, index: usize, reason: String) {
        self.host_changed |= reason == "Host display changed";
        for screen in &mut self.screens {
            if screen.remote == index {
                if screen.error.is_none() {
                    screen.error = Some(reason.clone());
                }
                screen.ready = false;
                screen.clear_video();
                screen.dirty = true;
            }
        }
    }
    /// Coalesced trackpad deltas and gesture ends of every monitor window.
    pub fn poll_scroll(&mut self, now: Instant) -> Result<()> {
        for screen in &mut self.screens {
            screen
                .scroll_queue
                .send_scroll(&self.events, screen.remote, screen.wheel.poll(now))?;
        }
        Ok(())
    }
    pub fn scroll_deadline(&self) -> Option<Instant> {
        self.screens
            .iter()
            .filter_map(|screen| screen.wheel.deadline())
            .min()
    }
    pub fn flush_scroll(&mut self, now: Instant) -> Result<()> {
        for screen in &mut self.screens {
            screen.scroll_queue.send_scroll(
                &self.events,
                screen.remote,
                screen.wheel.before_key(now),
            )?;
        }
        Ok(())
    }
    pub fn reset_scroll(&mut self, window: u32) -> Result<()> {
        if let Some(screen) = self
            .screens
            .iter_mut()
            .find(|s| s.canvas.window().id() == window)
        {
            screen
                .scroll_queue
                .send_scroll(&self.events, screen.remote, screen.wheel.reset())?;
        }
        Ok(())
    }
    /// macOS phases apply only to the monitor receiving the gesture.
    pub fn scroll_marker(
        &mut self,
        window: u32,
        marker: crate::scroll::Marker,
        now: Instant,
    ) -> Result<()> {
        if let Some(screen) = self
            .screens
            .iter_mut()
            .find(|s| s.canvas.window().id() == window)
        {
            screen.scroll_queue.send_scroll(
                &self.events,
                screen.remote,
                screen.wheel.marker(marker, now),
            )?;
        }
        Ok(())
    }
    pub fn stop(&mut self) {
        self.layout.all = false;
        self.rebuild = None;
        self.close_screens();
    }

    fn close_screens(&mut self) {
        if self.screens.is_empty() {
            return;
        }
        for screen in &mut self.screens {
            let _ =
                screen
                    .scroll_queue
                    .send_scroll(&self.events, screen.remote, screen.wheel.reset());
        }
        let _ = self.events.try_send(Event::ReleaseAll);
        let indices: std::collections::BTreeSet<_> =
            self.screens.drain(..).map(|s| s.remote).collect();
        for index in indices {
            let _ = self.events.try_send(Event::MonitorStream {
                index,
                enabled: false,
            });
        }
    }
    pub fn start(
        &mut self,
        video: &sdl2::VideoSubsystem,
        primary: i32,
        desktop: &Desktop,
        runtime: &Runtime,
    ) -> Result<()> {
        self.close_screens();
        self.rebuild = None;
        ensure!(
            desktop.multimonitor,
            "host does not support independent monitor streams"
        );
        self.layout.all = true;
        let locals = layout::local_names(video)?;
        self.layout.primary_local = locals
            .iter()
            .find(|(i, _)| *i == primary)
            .map(|(_, name)| name.clone());
        for (local, local_name, remote) in
            self.layout
                .mappings(&locals, primary, desktop.active_monitor, &desktop.monitors)
        {
            let window = video
                .window("Teleport - Additional Display", 1280, 720)
                .allow_highdpi()
                .resizable()
                .build()?;
            let window = crate::windowing::with_icon(window);
            let mut canvas = if self.options.software_renderer {
                crate::windowing::software(window)?
            } else {
                window.into_canvas().accelerated().build()?
            };
            crate::fullscreen::enter(canvas.window_mut(), video, local)?;
            let mut chrome = crate::fullscreen::Chrome::new();
            chrome.set_fullscreen(true);
            chrome.pixel_perfect = self.options.pixel_perfect;
            let mut screen = Screen {
                texture: None,
                presenter: None,
                #[cfg(target_os = "linux")]
                zero_copy: None,
                canvas,
                local,
                local_name,
                remote,
                desktop: None,
                chrome,
                scroll_queue: ScrollQueue::default(),
                wheel: crate::scroll::Scroller::new(
                    self.smooth_scroll,
                    self.options.scroll_speed,
                    self.options.scroll_direction,
                )
                .with_device(self.options.scroll_device),
                pipeline: None,
                worker: None,
                image: None,
                stats: Arc::default(),
                frame: None,
                size: (0, 0),
                ready: false,
                dirty: true,
                error: None,
                startup: Startup::default(),
                pointer: None,
                buttons: 0,
            };
            screen.start(&self.remote, &self.options, &self.events, runtime, desktop)?;
            self.screens.push(screen);
        }
        Ok(())
    }
    pub fn update(&mut self, index: usize, desktop: Desktop) -> Result<()> {
        protocol::validate_video_size(desktop.width, desktop.height)?;
        ensure!(
            desktop.version == protocol::VERSION
                && desktop.codec == self.codec
                && desktop.dynamic_range == self.options.dynamic_range
                && desktop.active_monitor == index,
            "invalid auxiliary stream metadata"
        );
        for screen in &mut self.screens {
            if screen.remote == index {
                // Encoder-only changes preserve the current gesture. A
                // resized virtual desktop changes the pointer mapping.
                if screen.desktop.as_ref().is_some_and(|old| {
                    (old.native_width, old.native_height)
                        != (desktop.native_width, desktop.native_height)
                }) {
                    screen.scroll_queue.send_scroll(
                        &self.events,
                        screen.remote,
                        screen.wheel.reset(),
                    )?;
                }
                screen.desktop = Some(desktop.clone());
                screen
                    .startup
                    .restart(&screen.stats, desktop.fps, Instant::now());
                screen.ready = false;
                screen.dirty = true;
                screen.frame = None;
                screen.texture = None;
            }
        }
        Ok(())
    }
    /// Returns true for every auxiliary-window event, including local-only input.
    pub fn event(
        &mut self,
        event: &SdlEvent,
        desktop: &Desktop,
        runtime: &Runtime,
        device: Option<crate::scroll::Device>,
    ) -> Result<bool> {
        if matches!(
            event,
            SdlEvent::RenderTargetsReset { .. } | SdlEvent::RenderDeviceReset { .. }
        ) {
            for screen in &mut self.screens {
                screen.texture = None;
                screen.dirty = true;
            }
            return Ok(false);
        }
        if matches!(event, SdlEvent::Display { .. }) {
            self.schedule();
            return Ok(false);
        }
        let Some(id) = event.get_window_id() else {
            return Ok(false);
        };
        let Some(position) = self
            .screens
            .iter()
            .position(|s| s.canvas.window().id() == id)
        else {
            return Ok(false);
        };
        let screen = &mut self.screens[position];
        screen.dirty = true;
        match *event {
            SdlEvent::Window {
                win_event: WindowEvent::Close,
                ..
            } => {
                self.stop();
                return Ok(true);
            }
            SdlEvent::Window {
                win_event: WindowEvent::FocusLost | WindowEvent::FocusGained,
                ..
            } => {
                screen.pointer = None;
                screen.buttons = 0;
                screen.scroll_queue.send_scroll(
                    &self.events,
                    screen.remote,
                    screen.wheel.reset(),
                )?;
            }
            SdlEvent::Window {
                win_event: WindowEvent::Leave,
                ..
            } => {
                screen.pointer = None;
            }
            SdlEvent::MouseMotion {
                x, y, mousestate, ..
            } => {
                screen.pointer = Some((x, y));
                screen.buttons = mousestate.to_sdl_state();
                screen.chrome.update(
                    screen.canvas.window().size().0,
                    screen.pointer,
                    screen.buttons != 0,
                );
            }
            SdlEvent::MouseButtonDown { x, y, .. } => {
                screen.pointer = Some((x, y));
                screen.buttons = 1;
            }
            SdlEvent::MouseButtonUp { x, y, .. } => {
                screen.pointer = Some((x, y));
                screen.buttons = 0;
            }
            _ => (),
        }
        if let SdlEvent::MouseButtonDown {
            mouse_btn: MouseButton::Left,
            x,
            y,
            ..
        } = *event
            && screen.chrome.visible()
            && screen
                .chrome
                .blocks_pointer(x, y, screen.canvas.window().size().0)
        {
            screen
                .scroll_queue
                .send_scroll(&self.events, screen.remote, screen.wheel.reset())?;
            send(&self.events, Event::ReleaseAll)?;
            let bar = crate::fullscreen::toolbar(screen.canvas.window().size().0);
            let local_x = x - bar.x();
            if local_x < 245
                && desktop.monitors.len() > 1
                && (screen.ready || screen.error.is_some())
            {
                let old = screen.remote;
                let mappings: Vec<_> = self.screens.iter().map(|s| s.remote).collect();
                let shared = mapping_shared(&mappings, position);
                if let Some(next) = next_monitor(old, desktop.monitors.len()) {
                    let screen = &mut self.screens[position];
                    if !shared {
                        send(
                            &self.events,
                            Event::MonitorStream {
                                index: old,
                                enabled: false,
                            },
                        )?;
                    }
                    screen.remote = next;
                    screen.start(&self.remote, &self.options, &self.events, runtime, desktop)?;
                    self.layout
                        .remember(Some(&screen.local_name), &desktop.monitors, next);
                }
            } else if (245..415).contains(&local_x) {
                self.stop();
            }
            return Ok(true);
        }
        let screen = &mut self.screens[position];
        // A stream restart can span a key or mouse release.
        if !screen.ready
            && !matches!(
                event,
                SdlEvent::KeyUp { .. } | SdlEvent::MouseButtonUp { .. }
            )
        {
            return Ok(true);
        }
        let window = screen.canvas.window().size();
        let motion = |x, y| {
            if !screen.ready {
                return None;
            }
            screen
                .chrome
                .pointer(x, y, window, screen.size)
                .map(|(x, y)| Event::MonitorMotion {
                    index: screen.remote,
                    x,
                    y,
                })
        };
        // Pointer movement and clicks never overtake coalesced scrolling.
        if matches!(
            event,
            SdlEvent::MouseMotion { .. }
                | SdlEvent::MouseButtonDown { .. }
                | SdlEvent::MouseButtonUp { .. }
        ) {
            screen.scroll_queue.send_scroll(
                &self.events,
                screen.remote,
                screen.wheel.flush(Instant::now()),
            )?;
        }
        match *event {
            SdlEvent::MouseMotion { x, y, .. } => {
                if let Some(event) = motion(x, y) {
                    send(&self.events, event)?;
                }
            }
            SdlEvent::MouseButtonDown {
                x, y, mouse_btn, ..
            }
            | SdlEvent::MouseButtonUp {
                x, y, mouse_btn, ..
            } => {
                if let Some(event_motion) = motion(x, y) {
                    send_pointer_input(&self.events, event_motion)?;
                    if let Some(button) = button(mouse_btn, self.extra_mouse_buttons) {
                        send(
                            &self.events,
                            Event::Button {
                                button,
                                down: matches!(event, SdlEvent::MouseButtonDown { .. }),
                            },
                        )?;
                    }
                } else if matches!(event, SdlEvent::MouseButtonUp { .. }) {
                    send(&self.events, Event::ReleaseAll)?;
                }
            }
            SdlEvent::MouseWheel {
                x,
                y,
                precise_x,
                precise_y,
                mouse_x,
                mouse_y,
                direction,
                ..
            } => {
                let now = Instant::now();
                let target = screen
                    .chrome
                    .pointer(mouse_x, mouse_y, window, screen.size)
                    .map_or(crate::scroll::Target::Outside, |(x, y)| {
                        crate::scroll::Target::Desktop(x, y)
                    });
                let batch = screen.wheel.wheel(
                    (x, y),
                    (precise_x, precise_y),
                    direction == sdl2::mouse::MouseWheelDirection::Flipped,
                    target,
                    device,
                    now,
                )?;
                screen
                    .scroll_queue
                    .send_scroll(&self.events, screen.remote, batch)?;
            }
            SdlEvent::KeyDown {
                scancode: Some(code),
                repeat: false,
                ..
            } => {
                if let Some(code) = protocol::evdev(code) {
                    send(&self.events, Event::Key { code, down: true })?;
                }
            }
            SdlEvent::KeyUp {
                scancode: Some(code),
                ..
            } => {
                if let Some(code) = protocol::evdev(code) {
                    send(&self.events, Event::Key { code, down: false })?;
                }
            }
            _ => (),
        }
        Ok(true)
    }
    pub fn draw(
        &mut self,
        runtime: &Runtime,
        font: &mut SessionFonts<'_>,
        theme: crate::appearance::Theme,
    ) -> Result<()> {
        if self
            .screens
            .iter()
            .any(|screen| screen.canvas.window().display_index().is_err())
        {
            self.schedule();
            return Ok(());
        }
        let mut failed = Vec::new();
        for screen in &mut self.screens {
            if let Err(error) = screen.draw(runtime, font, theme) {
                tracing::warn!(monitor=screen.remote,%error,"additional monitor stopped");
                screen.error = Some(error.to_string());
                screen.ready = false;
                screen.clear_video();
                screen.dirty = true;
                screen.chrome.set_fullscreen(true);
                failed.push(screen.remote);
            }
        }
        for index in failed {
            if !self
                .screens
                .iter()
                .any(|s| s.remote == index && s.worker.is_some())
            {
                let _ = self.events.try_send(Event::MonitorStream {
                    index,
                    enabled: false,
                });
            }
        }
        Ok(())
    }
}
/// Scroll events of a monitor window: its pointer positions are that
/// monitor's.
impl ScrollQueue {
    fn send_scroll(
        &mut self,
        events: &mpsc::Sender<Event>,
        remote: usize,
        batch: Vec<Event>,
    ) -> Result<()> {
        self.send(
            events,
            batch.into_iter().map(|event| match event {
                Event::Motion { x, y } => Event::MonitorMotion {
                    index: remote,
                    x,
                    y,
                },
                other => other,
            }),
        )
    }
}

impl Drop for Displays<'_> {
    fn drop(&mut self) {
        self.close_screens();
    }
}

// Each monitor stream generation has its own first-frame timeout. A
// temporary Metal drawable miss after startup does not restart that timer.
#[derive(Default)]
struct Startup(Option<Instant>);

impl Startup {
    fn restart(&mut self, stats: &crate::stats::StreamStats, fps: u32, now: Instant) {
        stats.stream_fps.store(fps.into(), Ordering::Relaxed);
        self.0 = Some(now + Duration::from_secs(20));
    }

    fn check(&mut self, ready: bool, now: Instant) -> Result<()> {
        if ready {
            self.0 = None;
        }
        ensure!(
            self.0.is_none_or(|deadline| now < deadline),
            "additional monitor produced no confirmed video"
        );
        Ok(())
    }
}

impl Screen {
    fn clear_video(&mut self) {
        self.worker = None;
        #[cfg(target_os = "linux")]
        {
            self.zero_copy = None;
        }
        self.pipeline = None;
        self.texture = None;
        self.presenter = None;
        self.frame = None;
        self.image = None;
    }

    fn start(
        &mut self,
        remote: &moq_net::broadcast::Consumer,
        options: &Options,
        events: &mpsc::Sender<Event>,
        runtime: &Runtime,
        desktop: &Desktop,
    ) -> Result<()> {
        self.clear_video();
        self.desktop = None;
        self.ready = false;
        self.error = None;
        self.stats = Arc::default();
        self.startup
            .restart(&self.stats, desktop.fps, Instant::now());
        let format = media::VideoFormat {
            codec: desktop.codec,
            dynamic_range: desktop.dynamic_range,
            chroma444: desktop.chroma_444,
            ten_bit: desktop.ten_bit,
        };
        let native = native_surface_enabled(options, format)?;
        let nv12 =
            desktop.dynamic_range == protocol::DynamicRange::Sdr && supports_nv12(&self.canvas);
        let uploaded = || {
            media::decoder_with_stats_presentation(
                options.software_decoder,
                self.stats.clone(),
                format,
                nv12,
                native,
            )
        };
        #[cfg(target_os = "linux")]
        let (pipeline, source, image) = {
            self.zero_copy = ZeroCopy::new(&self.canvas, options, nv12);
            self.zero_copy.as_ref().map_or_else(uploaded, |presenter| {
                media::decoder_with_gpu_frames(self.stats.clone(), format, &presenter.decoder)
            })?
        };
        #[cfg(not(target_os = "linux"))]
        let (pipeline, source, image) = uploaded()?;
        self.presenter = if native {
            sdr_presenter(self.canvas.window(), &pipeline)?
        } else if desktop.dynamic_range == protocol::DynamicRange::Hdr10 {
            Some(crate::hdr_present::HdrPresenter::new(self.canvas.window())?)
        } else {
            None
        };
        let remote = remote.clone();
        let index = self.remote;
        let codec = desktop.codec;
        let keyframe_requests = desktop.keyframe_requests;
        let stats = self.stats.clone();
        let output = events.clone();
        send(
            events,
            Event::MonitorStream {
                index,
                enabled: true,
            },
        )?;
        self.worker=Some(Network(runtime.spawn(async move {
            let track=tokio::time::timeout(Duration::from_secs(15),async { remote.track(&format!("monitor-{index}-{}",codec.track()))?.subscribe(media::video_subscription()).await.map_err(anyhow::Error::from) }).await.context("additional monitor subscription timed out")??;
            let (feedback,mut receive)=mpsc::channel(32);
            tokio::select! {
                result=media::receive_video_with_stats(track,source,feedback,stats,keyframe_requests,false)=>result,
                result=async { while let Some(event)=receive.recv().await { match event { Event::Feedback{queue_ms,dropped_groups} => output.send(Event::MonitorFeedback{index,queue_ms,dropped_groups}).await?, Event::RequestKeyframe{..} => { let _ = output.try_send(Event::RequestKeyframe{monitor:Some(index)}); } _ => {} } } Ok(()) }=>result,
            }
        })));
        self.pipeline = Some(pipeline);
        self.image = Some(image);
        self.dirty = true;
        Ok(())
    }
    fn draw(
        &mut self,
        runtime: &Runtime,
        font: &mut SessionFonts<'_>,
        theme: crate::appearance::Theme,
    ) -> Result<()> {
        if let Some(worker) = &mut self.worker {
            check_network(worker, runtime)?;
        }
        if let Some(pipeline) = &self.pipeline {
            pipeline.error()?;
        }
        self.dirty |= self.chrome.update(
            self.canvas.window().size().0,
            self.pointer,
            self.buttons != 0,
        );
        let frame = self.image.as_ref().and_then(|i| i.lock().unwrap().take());
        let mut new_frame = false;
        if let Some(frame) = frame
            && (frame.surface.is_none() || self.presenter.is_some())
            && self.desktop.as_ref().is_some_and(|d| {
                video_generation_matches(d.video_start_group, frame.video_group)
                    && frame.width == d.width
                    && frame.height == d.height
            })
            && frame.decoder_recovery
                == self
                    .stats
                    .decoder_recoveries
                    .load(std::sync::atomic::Ordering::Relaxed)
        {
            protocol::validate_video_size(frame.width, frame.height)?;
            new_frame = true;
            self.size = (frame.width, frame.height);
            self.ready = frame.surface.is_none() && frame.hdr.is_none() && frame.gpu.is_none();
            if self.ready {
                self.presenter = None;
            }
            #[cfg(target_os = "linux")]
            if frame.gpu.is_none() {
                self.zero_copy = None;
            }
            self.frame = Some(frame);
            self.dirty = true;
        }
        if !self.dirty {
            return self
                .startup
                .check(self.ready || self.error.is_some(), Instant::now());
        }
        self.dirty = false;
        let window = self.canvas.window().size();
        let output = self.canvas.output_size().map_err(anyhow::Error::msg)?;
        self.canvas.set_logical_size(0, 0)?;
        self.canvas
            .set_draw_color(sdl2::pixels::Color::RGB(12, 15, 20));
        self.canvas.clear();
        let dest = self.chrome.video_rect(output, self.size);
        #[cfg(target_os = "linux")]
        if let Some(gpu) = self.frame.as_ref().and_then(|frame| frame.gpu.as_ref()) {
            self.ready = ZeroCopy::draw_or_download(
                &mut self.zero_copy,
                &mut self.canvas,
                gpu,
                dest,
                self.pipeline.as_ref().context("missing monitor decoder")?,
            )?;
            if !self.ready {
                self.canvas
                    .set_logical_size(window.0.max(1), window.1.max(1))?;
                self.frame = None;
                return self.startup.check(false, Instant::now());
            }
        }
        if let Some(frame) = &self.frame
            && frame.surface.is_none()
            && frame.hdr.is_none()
            && frame.gpu.is_none()
        {
            validate_frame(frame)?;
            // Reuse a renderer-owned streaming texture. Explicit RAII destroys it
            // before the canvas; no borrowed SDL texture escapes its creator.
            let format = if frame.nv12.is_some() {
                PixelFormatEnum::NV12
            } else {
                PixelFormatEnum::RGB24
            };
            unsafe {
                let mut old_format = 0;
                let mut width = 0;
                let mut height = 0;
                if let Some(texture) = &self.texture {
                    sdl2::sys::SDL_QueryTexture(
                        texture.0.as_ptr(),
                        &mut old_format,
                        std::ptr::null_mut(),
                        &mut width,
                        &mut height,
                    );
                }
                if old_format != format as u32
                    || width != frame.width as i32
                    || height != frame.height as i32
                {
                    set_nv12_conversion();
                    self.texture = Some(Texture(
                        NonNull::new(sdl2::sys::SDL_CreateTexture(
                            self.canvas.raw(),
                            format as u32,
                            sdl2::sys::SDL_TextureAccess::SDL_TEXTUREACCESS_STREAMING as i32,
                            frame.width as i32,
                            frame.height as i32,
                        ))
                        .context(sdl2::get_error())?,
                    ));
                }
                let texture = self.texture.as_ref().unwrap().0.as_ptr();
                let result = if !new_frame
                    && old_format == format as u32
                    && width == frame.width as i32
                    && height == frame.height as i32
                {
                    // The previous video is already uploaded on a UI-only redraw.
                    0
                } else if let Some(nv) = &frame.nv12 {
                    sdl2::sys::SDL_UpdateNVTexture(
                        texture,
                        std::ptr::null(),
                        nv.y.as_ptr(),
                        nv.y_stride as i32,
                        nv.uv.as_ptr(),
                        nv.uv_stride as i32,
                    )
                } else {
                    sdl2::sys::SDL_UpdateTexture(
                        texture,
                        std::ptr::null(),
                        frame.data.as_ptr().cast(),
                        frame.stride as i32,
                    )
                };
                ensure!(
                    result == 0,
                    "auxiliary texture upload failed: {}",
                    sdl2::get_error()
                );
                ensure!(
                    sdl2::sys::SDL_RenderCopy(
                        self.canvas.raw(),
                        texture,
                        std::ptr::null(),
                        dest.raw()
                    ) == 0,
                    "auxiliary render failed: {}",
                    sdl2::get_error()
                );
            }
        }
        self.canvas
            .set_logical_size(window.0.max(1), window.1.max(1))?;
        let reveal = reveal_rect(window.0);
        let bar = crate::fullscreen::toolbar(window.0);
        if self.chrome.visible() {
            crate::appearance::rounded(&mut self.canvas, bar, theme.background, 14)?;
            let creator = self.canvas.texture_creator();
            let mut cache = std::collections::HashMap::new();
            let title = format!(
                "Local {} / Remote {} · Next",
                self.local + 1,
                self.remote + 1
            );
            for (x, width, label) in [(0, 245, title.as_str()), (245, 170, "Single display")] {
                let rect = Rect::new(bar.x() + x, bar.y(), width, bar.height());
                if self.pointer.is_some_and(|p| rect.contains_point(p)) {
                    crate::appearance::rounded(&mut self.canvas, rect, theme.hover, 14)?;
                }
                session_text(
                    &mut self.canvas,
                    &creator,
                    font,
                    &mut cache,
                    label,
                    Rect::new(rect.x() + 14, bar.y() + 17, width - 20, 20),
                    theme.ink,
                )?;
            }
            session_text(
                &mut self.canvas,
                &creator,
                font,
                &mut cache,
                self.error.as_deref().unwrap_or("Ctrl+Alt+K · Bind keys"),
                Rect::new(bar.x() + 429, bar.y() + 17, 196, 20),
                theme.ink,
            )?;
        } else {
            crate::appearance::rounded(&mut self.canvas, reveal, theme.accent, 2)?;
        }
        if let (Some(presenter), Some(frame)) = (&mut self.presenter, &self.frame) {
            let ui = Some(read_hdr_overlay(
                &mut self.canvas,
                if self.chrome.visible() { bar } else { reveal },
                window,
            )?);
            let overlays: Vec<_> = ui
                .iter()
                .map(|ui| crate::hdr_present::Overlay {
                    rect: ui.rect,
                    width: ui.width,
                    height: ui.height,
                    stride: ui.width as usize * 4,
                    rgba: &ui.pixels,
                })
                .collect();
            self.canvas.present();
            let outcome = if let Some(surface) = &frame.surface {
                match presenter.present_surface(surface, dest, &overlays, output) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        fallback_from_metal(
                            self.pipeline.as_ref().context("missing monitor decoder")?,
                            error,
                        )?;
                        self.presenter = None;
                        self.frame = None;
                        self.ready = false;
                        return self.startup.check(false, Instant::now());
                    }
                }
            } else {
                let hdr = frame.hdr.as_ref().context("native planes missing")?;
                presenter.present(
                    &crate::hdr_present::P010Frame {
                        width: frame.width,
                        height: frame.height,
                        y: &hdr.y,
                        uv: &hdr.uv,
                        y_stride: hdr.y_stride,
                        uv_stride: hdr.uv_stride,
                    },
                    dest,
                    &overlays,
                    output,
                )?
            };
            self.ready = matches!(
                outcome,
                crate::hdr_present::PresentOutcome::Presented { .. }
            );
            self.dirty |= !self.ready;
        } else {
            self.canvas.present();
        }
        self.startup
            .check(self.ready || self.error.is_some(), Instant::now())
    }
}

fn mapping_shared(mappings: &[usize], position: usize) -> bool {
    mappings.get(position).is_some_and(|index| {
        mappings
            .iter()
            .enumerate()
            .any(|(i, value)| i != position && value == index)
    })
}
fn next_monitor(current: usize, count: usize) -> Option<usize> {
    (count > 1 && current < count).then(|| (current + 1) % count)
}

fn validate_frame(frame: &media::Image) -> Result<()> {
    protocol::validate_video_size(frame.width, frame.height)?;
    let check = |bytes: &[u8], stride: usize, row: usize, rows: usize| -> Result<()> {
        ensure!(
            rows > 0 && stride >= row && stride <= i32::MAX as usize,
            "invalid auxiliary image stride"
        );
        let required = stride
            .checked_mul(rows - 1)
            .and_then(|n| n.checked_add(row))
            .context("auxiliary image plane overflow")?;
        ensure!(required <= bytes.len(), "truncated auxiliary image plane");
        Ok(())
    };
    if let Some(nv) = &frame.nv12 {
        ensure!(
            frame.width.is_multiple_of(2) && frame.height.is_multiple_of(2),
            "odd auxiliary NV12 dimensions"
        );
        check(
            &nv.y,
            nv.y_stride,
            frame.width as usize,
            frame.height as usize,
        )?;
        check(
            &nv.uv,
            nv.uv_stride,
            frame.width as usize,
            frame.height as usize / 2,
        )?;
    } else {
        check(
            &frame.data,
            frame.stride,
            frame.width as usize * 3,
            frame.height as usize,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auxiliary_restart_gets_a_fresh_deadline_and_decoder_rate() -> Result<()> {
        let mut startup = Startup::default();
        let stats = crate::stats::StreamStats::default();
        let now = Instant::now();
        startup.restart(&stats, 60, now);
        startup.check(true, now)?;
        let later = now + Duration::from_secs(30);
        startup.check(false, later)?;
        startup.restart(&stats, 180, later);
        assert_eq!(stats.stream_fps.load(Ordering::Relaxed), 180);
        startup.check(false, later)?;
        let deadline = later + Duration::from_secs(20);
        assert!(startup.check(false, deadline).is_err());
        startup.check(true, deadline)?;
        Ok(())
    }

    #[test]
    fn auxiliary_scroll_flushes_to_its_monitor_before_modifier_release() -> Result<()> {
        use crate::scroll::{Direction, Scroller, Target};
        let start = Instant::now();
        let mut wheel = Scroller::new(true, 1., Direction::Auto);
        let mut queue = ScrollQueue::default();
        let (sender, mut receiver) = mpsc::channel(8);
        for ms in [0, 1] {
            let batch = wheel.wheel(
                (0, 0),
                (0., 0.25),
                false,
                Target::Desktop(0.25, 0.5),
                None,
                start + Duration::from_millis(ms),
            )?;
            queue.send_scroll(&sender, 1, batch)?;
        }
        queue.send_scroll(
            &sender,
            1,
            wheel.before_key(start + Duration::from_millis(2)),
        )?;
        send(
            &sender,
            Event::Key {
                code: 29,
                down: false,
            },
        )?;
        queue.send_scroll(&sender, 1, wheel.reset())?;
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::MonitorMotion { index: 1, .. })
        ));
        for _ in 0..2 {
            assert!(matches!(
                receiver.try_recv(),
                Ok(Event::ScrollSmooth {
                    dy: 2.5,
                    finish: false,
                    ..
                })
            ));
        }
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Key { down: false, .. })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::ScrollSmooth { finish: true, .. })
        ));
        Ok(())
    }

    #[test]
    fn monitor_remapping_wraps_and_shared_tracks_remain_live() {
        assert_eq!(next_monitor(0, 2), Some(1));
        assert_eq!(next_monitor(1, 2), Some(0));
        assert_eq!(next_monitor(0, 1), None);
        assert_eq!(next_monitor(0, 0), None);
        assert!(!mapping_shared(&[0, 1], 0));
        assert!(mapping_shared(&[1, 1], 0));
        assert!(mapping_shared(&[1, 1], 1));
        assert!(!mapping_shared(&[1], 0));
        assert!(!mapping_shared(&[], 0));
    }
    fn frame() -> media::Image {
        media::Image {
            decoded_at: Instant::now(),
            latency: None,
            decoder_recovery: 0,
            video_group: Some(0),
            data: vec![0; 12],
            width: 2,
            height: 2,
            stride: 6,
            hdr: None,
            nv12: None,
            surface: None,
            gpu: None,
        }
    }
    #[test]
    fn auxiliary_upload_rejects_short_rgb_and_overflowing_strides() {
        let mut image = frame();
        assert!(validate_frame(&image).is_ok());
        image.data.truncate(11);
        assert!(validate_frame(&image).is_err());
        image.stride = usize::MAX;
        assert!(validate_frame(&image).is_err());
    }
    #[test]
    fn auxiliary_nv12_checks_both_planes_and_even_dimensions() {
        let mut image = frame();
        image.nv12 = Some(media::Nv12Image {
            y: vec![0; 4],
            uv: vec![0; 2],
            y_stride: 2,
            uv_stride: 2,
        });
        assert!(validate_frame(&image).is_ok());
        image.nv12.as_mut().unwrap().uv.truncate(1);
        assert!(validate_frame(&image).is_err());
        image.width = 3;
        assert!(validate_frame(&image).is_err());
    }
}
