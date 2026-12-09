use std::path::{Path, PathBuf};

use fluxa_host::mpv::{self, Chapters};
use fluxa_host::{PlaybackStats, VideoBackend, VideoCommand, VideoStatus, VideoTrack};
use fluxa_mpv::{MpvClientHandle, MpvRenderState, PlayerEvent};
use glow::HasContext;
use serde_json::Value;
use wgpu::hal::api::Gles;

use crate::glcompat::{self, proc_address};

/// HTTPS trust for mpv's FFmpeg (mbedTLS), which has no store of its own on
/// the TV and verifies by default: every https stream failed "certificate is
/// not correctly signed by the trusted CA" (S95C). The Mozilla bundle the
/// package ships as lib/mpv-ca.pem first, then the TV's own stores.
fn ca_file() -> Option<String> {
    let packaged = crate::app::library_directory().map(|lib| lib.join("mpv-ca.pem"));
    let found = packaged
        .into_iter()
        .chain(
            [
                "/opt/share/cert-svc/ca-certificate.crt",
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/ssl/ca-bundle.pem",
                "/etc/pki/tls/certs/ca-bundle.crt",
            ]
            .map(PathBuf::from),
        )
        .find(|path| std::fs::File::open(path).is_ok());
    match &found {
        Some(path) => eprintln!("fluxa: mpv tls-ca-file {}", path.display()),
        None => eprintln!("fluxa: no CA file for mpv, https streams will fail"),
    }
    found.map(|path| path.to_string_lossy().into_owned())
}

/// Runs mpv's GL work inside wgpu's GLES context. GL errors left by wgpu are
/// logged before, mpv's after (`stage`); then the state mpv changed goes back
/// to the defaults wgpu assumes, and wgpu's vertex array is bound again.
fn with_gl<R>(
    device: &wgpu::Device,
    stage: &str,
    f: impl FnOnce(&glow::Context) -> R,
) -> Result<R, String> {
    let hal = unsafe { device.as_hal::<Gles>() }.ok_or("not a GLES device")?;
    let gl = hal.context().lock();
    // The context mpv gets: every setup/close, the first frames of render.
    static RENDERS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if stage != "mpv render" || RENDERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
        glcompat::log_context(stage);
    }
    glcompat::log_info(&gl);
    glcompat::check_errors(&gl, "wgpu");
    let vertex_array = unsafe { gl.get_parameter_i32(glow::VERTEX_ARRAY_BINDING) };
    // mpv starts from GL defaults too: nothing wgpu left bound (an unpack
    // buffer turns mpv's texture uploads into buffer reads).
    glcompat::reset_after_mpv(&gl);
    let result = f(&gl);
    glcompat::check_errors(&gl, stage);
    glcompat::reset_after_mpv(&gl);
    unsafe {
        gl.bind_vertex_array(
            std::num::NonZeroU32::new(vertex_array as u32).map(glow::NativeVertexArray),
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.active_texture(glow::TEXTURE0);
    }
    Ok(result)
}

struct Player {
    render: MpvRenderState,
    client: MpvClientHandle,
    texture: wgpu::Texture,
    framebuffer: glow::NativeFramebuffer,
    device: wgpu::Device,
    first_frame: bool,
    chapters: Chapters,
}

impl Player {
    fn open(
        device: &wgpu::Device,
        window: usize,
        size: [u32; 2],
        url: &str,
        options: &TizenOptions,
        env_file: &Path,
    ) -> Result<Self, String> {
        glcompat::load()?;
        options.apply_env(env_file);
        let window = window.to_string();
        let (ahead, behind) = options.cache_bytes();
        // mpv's own messages straight to stderr (fluxa.log) as they happen,
        // so a crash inside mpv (render context setup, esplus) still leaves
        // its last lines; the client log only reaches the log when polled.
        let msg_level = std::env::var("FLUXA_MPV_MSG_LEVEL").unwrap_or_else(|_| "all=v".to_owned());
        let ca = ca_file();
        let mut mpv_options: Vec<(&str, &str)> = Vec::new();
        mpv_options.extend_from_slice(&[
            ("terminal", "yes"),
            ("input-terminal", "no"),
            ("term-osd", "no"),
            ("msg-color", "no"),
            ("msg-time", "yes"),
            ("msg-level", &msg_level),
            ("wid", &window),
            ("ao", "esplus"),
            ("hwdec", "no"),
            // Surround: mpv's default (auto-safe); ao_esplus allows
            // multichannel itself when MPV_ESPLUS_AUDIO=surround.
            (
                "audio-channels",
                if options.surround() {
                    "auto-safe"
                } else {
                    "stereo"
                },
            ),
            ("vd-queue-enable", "yes"),
            ("vd-queue-max-secs", "2"),
            ("gapless-audio", "no"),
            // mpv draws: keyframe seeks only. The TV hands pictures back once
            // it is ready, which needs mpv's audio, which waits for a picture
            // at or after the seek point: mpv's stand-in picture is at the
            // keyframe (Nuvio, S95C).
            (
                "hr-seek",
                if options.mpv_draws() { "no" } else { "default" },
            ),
            ("sub-font-provider", "none"),
            // As the Nuvio Tizen app: only the byte limit (Settings > Tizen >
            // mpv memory cache) caps the read-ahead. A 20 s cap here left the
            // S95C stalling ~2 s every ~40 s on a 1080p HEVC debrid stream:
            // the cache emptied at once and mpv paused to refill it.
            ("cache-secs", "36000"),
            ("demuxer-max-bytes", ahead),
            ("demuxer-max-back-bytes", behind),
            // mpv's own decoder (Hi10P, a video the TV refuses), from Nuvio's
            // S95C tests: 4 frame threads (6 pushed free memory down and the
            // kernel spent cores reclaiming); no direct rendering (Hi10P hung
            // on its first picture); no deblocking on non-reference pictures
            // and late pictures dropped in the decoder.
            ("vd-lavc-threads", "4"),
            ("vd-lavc-dr", "no"),
            ("vd-lavc-skiploopfilter", "nonref"),
            ("framedrop", "decoder+vo"),
            // Nuvio's: a stalled debrid link gives up after 30 s, not 60.
            ("network-timeout", "30"),
        ]);
        if !options.mpv_draws() {
            // The TV draws the video on its plane under the window and Fluxa
            // lays mpv's picture straight over it (passthrough): mpv's own
            // background has to be clear, or it covers the video in black
            // and the subtitles blend onto that black (S95C; Nuvio sets the
            // same).
            mpv_options.push(("background-color", "#00000000"));
        }
        if let Some(ca) = ca.as_deref() {
            mpv_options.push(("tls-ca-file", ca));
            mpv_options.push(("tls-verify", "yes"));
        }
        let (mut client, mut render) = MpvClientHandle::new_embedded(&mpv_options)?;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("mpv overlay"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let name = match unsafe { texture.as_hal::<Gles>() }.map(|hal| hal.inner.clone()) {
            Some(wgpu::hal::gles::TextureInner::Texture { raw, .. }) => raw,
            _ => return Err("mpv overlay is not a GL texture".into()),
        };
        let framebuffer = with_gl(device, "mpv render context", |gl| unsafe {
            let framebuffer = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(name),
                0,
            );
            eprintln!(
                "fluxa-gl: overlay framebuffer {framebuffer:?} on texture {name:?} {}x{}: status 0x{:04x}",
                size[0],
                size[1],
                gl.check_framebuffer_status(glow::FRAMEBUFFER)
            );
            glcompat::check_errors(gl, "overlay framebuffer");
            eprintln!("fluxa-gl: mpv_render_context_create (OpenGL) start");
            let created = render.create_opengl_context(proc_address);
            eprintln!("fluxa-gl: mpv_render_context_create -> {created:?}");
            created?;
            Ok::<_, String>(framebuffer)
        })??;
        client.load(url, None)?;
        Ok(Self {
            render,
            client,
            texture,
            framebuffer,
            device: device.clone(),
            first_frame: false,
            chapters: Chapters::default(),
        })
    }

    fn close(self) {
        let Self {
            render,
            client,
            framebuffer,
            device,
            ..
        } = self;
        let _ = crate::mainthread::off_main(|| client.command(&["stop"]));
        let _ = with_gl(&device, "mpv close", |gl| unsafe {
            drop(render);
            gl.delete_framebuffer(framebuffer);
        });
        crate::mainthread::off_main(move || drop(client));
    }

    fn draw(&mut self, device: &wgpu::Device) -> Result<Option<wgpu::TextureView>, String> {
        let client = &mut self.client;
        let chapters = &mut self.chapters;
        crate::mainthread::off_main(|| {
            for (name, value) in take_properties() {
                let result = client.command(&["set", &name, &value]);
                eprintln!("fluxa: network mpv set {name}={value}: {result:?}");
            }
            for event in client.poll_events() {
                match event {
                    PlayerEvent::EndFile {
                        error: Some(error), ..
                    } => {
                        for line in client.recent_log_lines() {
                            eprintln!("mpv: {line}");
                        }
                        return Err(error);
                    }
                    PlayerEvent::FileLoaded => chapters.load(client),
                    _ => {}
                }
            }
            Ok(())
        })?;
        let size = [self.texture.width() as i32, self.texture.height() as i32];
        let overlay = self.framebuffer;
        let framebuffer = overlay.0.get();
        let render = &mut self.render;
        let drawn = with_gl(device, "mpv render", |gl| {
            let drawn = render.render_opengl_frame(framebuffer, size[0], size[1]);
            if matches!(drawn, Ok(true)) {
                render.report_swap();
                probe_pixels(gl, overlay, size);
            }
            drawn
        })??;
        if !drawn {
            return Ok(None);
        }
        self.first_frame = true;
        Ok(Some(self.texture.create_view(&Default::default())))
    }
}

static PROPERTIES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// An mpv property for the playing video, set at its next drawn frame (the
/// LAN test command `/cmd/mpv`).
pub fn queue_property(name: String, value: String) {
    if let Ok(mut queue) = PROPERTIES.lock() {
        queue.push((name, value));
    }
}

fn take_properties() -> Vec<(String, String)> {
    PROPERTIES
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
}

/// Every 5 s of drawing: three pixels of mpv's picture (centre, upper left
/// and lower right quarter) and the frame count, so the log tells a black
/// picture from mpv apart from one Fluxa does not show.
fn probe_pixels(gl: &glow::Context, framebuffer: glow::NativeFramebuffer, size: [i32; 2]) {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static NEXT: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
    let Ok(mut next) = NEXT.lock() else {
        return;
    };
    let now = Instant::now();
    let (due, frames) = next.get_or_insert((now, 0));
    *frames += 1;
    if now < *due {
        return;
    }
    *due = now + Duration::from_secs(5);
    let points = [
        (size[0] / 2, size[1] / 2),
        (size[0] / 4, size[1] / 4),
        (size[0] * 3 / 4, size[1] * 3 / 4),
    ];
    let mut pixels = Vec::new();
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
        for (x, y) in points {
            let mut rgba = [0u8; 4];
            gl.read_pixels(
                x,
                y,
                1,
                1,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut rgba)),
            );
            pixels.push(format!(
                "({x},{y}) {:02x}{:02x}{:02x}{:02x}",
                rgba[0], rgba[1], rgba[2], rgba[3]
            ));
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    }
    eprintln!(
        "fluxa-gl: mpv picture after {} frames: {}",
        frames,
        pixels.join(" ")
    );
}

/// Settings > Tizen (keys `tizen*` in the settings manifest), read when a
/// video opens. mpv's Tizen switches are environment variables read per open
/// (tizen_esplus.c, ao_esplus.c, sd_ass.c, vo_libmpv.c); SIZECHECK only at the
/// first esplus load of the process.
#[derive(Clone, Debug)]
struct TizenOptions {
    video_output: String,
    gl_buffer: String,
    renderer: String,
    hdr10_plus: bool,
    hi10_deblock: bool,
    cache: String,
    audio: String,
    subtitle_render: String,
    ass_mode: String,
    lan_log: bool,
    esplus_serial: bool,
    size_check: bool,
    decoded_probe: String,
}

impl Default for TizenOptions {
    fn default() -> Self {
        Self::from_settings(&Value::Null)
    }
}

impl TizenOptions {
    fn from_settings(settings: &Value) -> Self {
        let text = |key: &str, choices: &[&str]| {
            settings
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| choices.contains(value))
                .unwrap_or(choices[0])
                .to_owned()
        };
        let flag = |key: &str, default: bool| {
            settings
                .get(key)
                .and_then(Value::as_bool)
                .unwrap_or(default)
        };
        Self {
            video_output: text("tizenVideoOutput", &["gl", "plane"]),
            gl_buffer: text("tizenGlBuffer", &["ref", "copy", "scale"]),
            renderer: text("tizenRenderer", &["gpu", "gpu-next"]),
            hdr10_plus: flag("tizenHdr10Plus", false),
            hi10_deblock: flag("tizenHi10Deblock", false),
            cache: text("tizenCache", &["small", "medium", "large"]),
            audio: text("tizenAudio", &["surround", "stereo"]),
            subtitle_render: text("tizenSubtitleRender", &["optimized", "full"]),
            ass_mode: text("tizenAssMode", &["performance", "ultra", "off"]),
            lan_log: flag("tizenLanLog", true),
            esplus_serial: flag("tizenEsplusSerial", false),
            size_check: flag("tizenSizeCheck", false),
            decoded_probe: text("tizenDecodedProbe", &["off", "picture", "frames"]),
        }
    }

    fn mpv_draws(&self) -> bool {
        self.video_output == "gl"
    }

    fn surround(&self) -> bool {
        self.audio == "surround"
    }

    fn cache_bytes(&self) -> (&'static str, &'static str) {
        match self.cache.as_str() {
            "medium" => ("64MiB", "16MiB"),
            "large" => ("150MiB", "50MiB"),
            _ => ("32MiB", "8MiB"),
        }
    }

    fn apply_env(&self, env_file: &Path) {
        let on = |value: bool| if value { "1" } else { "0" };
        let mut pairs = vec![
            ("MPV_ESPLUS_VIDEO", self.video_output.as_str()),
            ("MPV_ESPLUS_GLBUF", self.gl_buffer.as_str()),
            ("MPV_ESPLUS_HDR10PLUS", on(self.hdr10_plus)),
            ("MPV_NV_HI10_NODEBLOCK", on(!self.hi10_deblock)),
            ("MPV_ESPLUS_AUDIO", self.audio.as_str()),
            ("MPV_NV_ASS_SPLIT", on(self.subtitle_render == "optimized")),
            (
                "LIBASS_EXPERIMENTAL_EDGES",
                match self.ass_mode.as_str() {
                    "ultra" => "2",
                    "off" => "0",
                    _ => "1",
                },
            ),
            // The plane is bound on the app's main thread through the runner
            // (mainthread.rs), as Nuvio does; mpv's own thread (KhooLy's
            // original) only without one.
            (
                "MPV_ESPLUS_BIND",
                if crate::mainthread::installed() {
                    "main"
                } else {
                    "mpv"
                },
            ),
            ("MPV_ESPLUS_SERIAL", on(self.esplus_serial)),
            ("MPV_ESPLUS_SIZECHECK", on(self.size_check)),
            (
                "MPV_ESPLUS_DECODED",
                match self.decoded_probe.as_str() {
                    "picture" => "1",
                    "frames" => "2",
                    _ => "0",
                },
            ),
        ];
        if self.renderer == "gpu" {
            pairs.push(("MPV_RENDER_RENDERER", "gpu"));
        } else {
            unsafe { std::env::remove_var("MPV_RENDER_RENDERER") };
        }
        let runner = crate::mainthread::runner();
        if crate::mainthread::installed() {
            pairs.push(("MPV_ESPLUS_RUNNER", runner.as_str()));
        } else {
            unsafe { std::env::remove_var("MPV_ESPLUS_RUNNER") };
        }
        for (key, value) in &pairs {
            unsafe { std::env::set_var(key, value) };
        }
        eprintln!(
            "fluxa: tizen settings: video {} buffers {} renderer {} hdr10+ {} hi10p-deblock {} \
             cache {} audio {} subtitles {} ass {} serial {} sizecheck {} probe {} lan-log {}",
            self.video_output,
            self.gl_buffer,
            self.renderer,
            self.hdr10_plus,
            self.hi10_deblock,
            self.cache,
            self.audio,
            self.subtitle_render,
            self.ass_mode,
            self.esplus_serial,
            self.size_check,
            self.decoded_probe,
            self.lan_log,
        );
        crate::app::apply_mpv_env("", Some(env_file));
    }
}

pub struct TizenVideo {
    window: usize,
    size: [u32; 2],
    env_file: PathBuf,
    options: TizenOptions,
    player: Option<Player>,
    error: Option<String>,
}

impl TizenVideo {
    pub fn new(window: usize, size: [u32; 2], env_file: PathBuf) -> Self {
        Self {
            window,
            size,
            env_file,
            options: TizenOptions::default(),
            player: None,
            error: None,
        }
    }

    fn fail(&mut self, error: String) {
        eprintln!("fluxa: playback failed: {error}");
        self.close();
        self.error = Some(error);
    }

    fn close(&mut self) {
        if let Some(player) = self.player.take() {
            player.close();
        }
    }
}

impl VideoBackend for TizenVideo {
    fn load(&mut self, _instance: &wgpu::Instance, device: &wgpu::Device, url: &str) {
        crate::mainthread::drain();
        self.close();
        self.error = None;
        match Player::open(
            device,
            self.window,
            self.size,
            url,
            &self.options,
            &self.env_file,
        ) {
            Ok(player) => self.player = Some(player),
            Err(error) => self.fail(error),
        }
    }

    fn configure(&mut self, settings: &Value) {
        self.options = TizenOptions::from_settings(settings);
        crate::lanlog::set_enabled(self.options.lan_log);
    }

    fn previews(&self) -> bool {
        false
    }

    fn stop(&mut self) {
        crate::mainthread::drain();
        self.close();
        self.error = None;
    }

    fn command(&mut self, command: VideoCommand) {
        let Some(player) = self.player.as_mut() else {
            return;
        };
        let client = &player.client;
        let result = crate::mainthread::off_main(|| match command {
            VideoCommand::TogglePause => client.command(&["cycle", "pause"]),
            VideoCommand::ToggleMute => client.command(&["cycle", "mute"]),
            VideoCommand::Seek(delta) => client.command(&["seek", &delta.to_string(), "relative"]),
            VideoCommand::SeekTo(position) => client.seek_to(position),
            VideoCommand::SelectTracks(selection) => mpv::select_tracks(client, &selection),
            VideoCommand::SetVolume(volume) => {
                client.command(&["set", "volume", &volume.to_string()])
            }
            VideoCommand::SetSpeed(rate) => client.command(&["set", "speed", &rate.to_string()]),
            VideoCommand::Mpv(args) => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                client.command(&args)
            }
            VideoCommand::Fit(mode) => mpv::set_fit(client, &mode),
            VideoCommand::Shaders(_) | VideoCommand::Motion(_) => Ok(()),
        });
        if let Err(error) = result {
            eprintln!("fluxa: mpv command failed: {error}");
        }
    }

    fn render(&mut self, device: &wgpu::Device) -> Option<wgpu::TextureView> {
        crate::mainthread::drain();
        match self.player.as_mut()?.draw(device) {
            Ok(view) => view,
            Err(error) => {
                self.fail(error);
                None
            }
        }
    }

    fn status(&mut self) -> VideoStatus {
        let error = self.error.clone();
        match self.player.as_mut() {
            Some(player) => crate::mainthread::off_main(|| {
                mpv::status(
                    &mut player.client,
                    player.first_frame,
                    &player.chapters,
                    error,
                )
            }),
            None => VideoStatus {
                error: self.error.clone(),
                volume: 100.0,
                ..VideoStatus::default()
            },
        }
    }

    fn tracks(&mut self) -> Vec<VideoTrack> {
        self.player
            .as_ref()
            .map(|player| crate::mainthread::off_main(|| mpv::list_tracks(&player.client)))
            .unwrap_or_default()
    }

    fn stats(&mut self) -> Option<PlaybackStats> {
        let player = self.player.as_ref()?;
        Some(crate::mainthread::off_main(|| mpv::stats(&player.client)))
    }

    fn release_start(&mut self) {
        if let Some(player) = self.player.as_mut() {
            crate::mainthread::off_main(|| player.client.release_start());
        }
    }

    fn passthrough(&self) -> bool {
        true
    }
}
