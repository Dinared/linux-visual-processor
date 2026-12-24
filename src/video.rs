//! Records the game's picture before any effect is applied, and turns recordings into videos that
//! show it before and after. All encoding is done by ffmpeg.

use crate::config::{EffectOptions, Mode, Scaling, Generator};
use crate::compositor::{self, Event};
use crate::gpu::chain::{Chain, Library};
use crate::gpu::compose::{Composer, InFlight};
use crate::gpu::{Buffer, DescriptorPool, Gpu, Image, dmabuf};
use crate::render::{MAX_LAYERS, Mailbox};
use crate::scene::{Content, Layer, Pixels, Scene};
use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use clap::ValueEnum;
use smithay::reexports::calloop::channel::{self as event_channel, Channel};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Recordings are large, so a forgotten one must not fill the disk.
const LONGEST: Duration = Duration::from_secs(300);

const QUIET: [&str; 5] = ["-hide_banner", "-loglevel", "error", "-nostdin", "-y"];
/// Frames that may be drawn or waiting for the encoder at the same time.
const BUFFERS: usize = 10;

fn ffmpeg(args: &[&str]) -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(QUIET).args(args);
    command
}

fn spawn(command: &mut Command) -> Result<Child> {
    command.spawn().with_context(|| format!("could not run {}", command.get_program().display()))
}

/// Waits for ffmpeg to finish and checks that it worked.
fn finish(mut child: Child) -> Result<()> {
    drop(child.stdin.take());
    let status = child.wait()?;
    if !status.success() {
        bail!("ffmpeg failed ({status})");
    }
    Ok(())
}

/// Writes frames to a file in the background.
pub struct Recorder {
    pub size: (u32, u32),
    path: PathBuf,
    frames: Option<Sender<Buffer>>,
    /// Written frames, to be used again.
    spare: Receiver<Buffer>,
    writer: Option<JoinHandle<Result<()>>>,
    start: Instant,
    written: u32,
    dropped: u32,
}

impl Recorder {
    pub fn new(gpu: &Arc<Gpu>, size: (u32, u32)) -> Result<Self> {
        let dir = videos_dir().join("linux-visual-processor");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let name = local_time();
        let path = (1..)
            .map(|i| dir.join(if i == 1 { format!("{name}.mkv") } else { format!("{name} {i}.mkv") }))
            .find(|p| !p.exists())
            .unwrap();
        // RGB keeps all color detail, which the effects should see.
        let mut encoder = Command::new("nice");
        encoder.args(["-n", "10"]).arg("ffmpeg").args(QUIET);
        encoder
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{}x{}", size.0, size.1)])
            // The rate only sets how exact the timestamps are.
            .args(["-framerate", "1000", "-use_wallclock_as_timestamps", "1", "-i", "pipe:0", "-fps_mode", "passthrough"])
            .args(["-c:v", "libx264rgb", "-preset", "ultrafast", "-crf", "6"])
            .arg(&path);
        let mut child = spawn(encoder.stdin(Stdio::piped()))?;
        let (frames, receiver) = channel::<Buffer>();
        let (done, spare) = channel();
        for _ in 0..BUFFERS {
            let len = size.0 as usize * size.1 as usize * 4;
            let _ = done.send(Buffer::new(gpu, len, vk::BufferUsageFlags::TRANSFER_DST)?);
        }
        let writer = std::thread::spawn(move || {
            let mut pipe = child.stdin.take().unwrap();
            for frame in receiver {
                // ffmpeg has already said why if this fails.
                if pipe.write_all(frame.bytes()).is_err() {
                    break;
                }
                let _ = done.send(frame);
            }
            drop(pipe);
            finish(child)
        });
        log::info!("recording to {}", path.display());
        Ok(Self { size, path, frames: Some(frames), spare, writer: Some(writer), start: Instant::now(), written: 0, dropped: 0 })
    }

    /// Memory for the next frame. Never waits: the game matters more than the recording.
    pub fn buffer(&mut self) -> Option<Buffer> {
        let buffer = self.spare.try_recv().ok();
        self.dropped += buffer.is_none() as u32;
        buffer
    }

    pub fn push(&mut self, frame: Buffer) {
        if self.frames.as_ref().unwrap().send(frame).is_ok() {
            self.written += 1;
        } else {
            self.dropped += 1;
        }
    }

    pub fn is_too_long(&self) -> bool {
        self.start.elapsed() > LONGEST
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.frames = None;
        match self.writer.take().unwrap().join() {
            Ok(Ok(())) => log::info!("saved {} ({} frames, {} lost)", self.path.display(), self.written, self.dropped),
            Ok(Err(e)) => log::error!("the recording failed: {e:#}"),
            Err(_) => log::error!("the recording failed"),
        }
    }
}

fn videos_dir() -> PathBuf {
    let output = Command::new("xdg-user-dir").arg("VIDEOS").output().ok();
    let dir = output.map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    dir.filter(|d| d.is_absolute()).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()))
}

fn local_time() -> String {
    // SAFETY: plain C calls on local variables; the format is a C string and fits the buffer.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let mut text = [0u8; 32];
        let n = libc::strftime(text.as_mut_ptr().cast(), text.len(), c"%Y-%m-%d %H-%M-%S".as_ptr(), &tm);
        String::from_utf8_lossy(&text[..n]).into_owned()
    }
}

/// Part of a recording to use, in seconds.
pub struct Range {
    pub start: f64,
    pub duration: Option<f64>,
}

struct Info {
    size: (u32, u32),
    fps: f64,
}

fn probe(input: &Path) -> Result<Info> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_packets", "-of", "default=noprint_wrappers=1"])
        .args(["-show_entries", "stream=width,height,nb_read_packets:format=duration"])
        .arg(input)
        .stderr(Stdio::inherit())
        .output()
        .context("could not run ffprobe")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let get = |key: &str| -> Result<f64> {
        let value = text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
        value.and_then(|v| v.parse().ok()).with_context(|| format!("{} has no {key}", input.display()))
    };
    let fps = (get("nb_read_packets")? / get("duration")?).clamp(1.0, 480.0);
    // Recordings begin and end between frames, so the average is slightly off.
    let usual = [30.0, 60.0, 120.0].into_iter().find(|u| (fps / u - 1.0).abs() < 0.015);
    Ok(Info { size: (get("width")? as u32, get("height")? as u32), fps: usual.unwrap_or(fps) })
}

const H264: [&str; 14] = [
    "-c:v", "libx264", "-preset", "fast", "-crf", "14", "-pix_fmt", "yuv420p", "-colorspace", "bt709",
    "-color_primaries", "bt709", "-color_trc", "bt709",
];

/// Applies `mode` to every frame of a recording. Returns the number and the size of the frames.
fn convert(
    gpu: &Arc<Gpu>,
    input: &Path,
    info: &Info,
    range: &Range,
    mode: &Mode,
    window: (u32, u32),
    output: &Path,
) -> Result<(u32, (u32, u32))> {
    let mut library = Library::default();
    let mut chain = Chain::new(gpu, &mut library, mode, info.size, window)?;
    let (w, h) = chain.output().size;

    let mut decoder = decode(input, range, "rgba")?;
    let mut encoder = spawn(
        ffmpeg(&["-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{w}x{h}"), "-r", &info.fps.to_string()])
            // Players need even sizes.
            .args(["-i", "pipe:0", "-vf"])
            .arg("pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv")
            .args(H264)
            .args(["-movflags", "+faststart"])
            .arg(output)
            .stdin(Stdio::piped()),
    )?;
    let mut frames = decoder.stdout.take().unwrap();
    let mut frame = vec![0; info.size.0 as usize * info.size.1 as usize * 4];
    let mut count = 0;
    while frames.read_exact(&mut frame).is_ok() {
        count += 1;
        chain.input.upload(&frame)?;
        gpu.run_once(|cmd| chain.record(cmd))?;
        if encoder.stdin.as_mut().unwrap().write_all(&chain.output().download()?).is_err() {
            break;
        }
    }
    finish(encoder)?;
    finish(decoder)?;
    Ok((count, (w, h)))
}

/// Starts decoding a recording to raw frames.
fn decode(input: &Path, range: &Range, format: &str) -> Result<Child> {
    let mut decoder = ffmpeg(&["-ss", &range.start.to_string()]);
    if let Some(duration) = range.duration {
        decoder.args(["-t", &duration.to_string()]);
    }
    decoder.arg("-i").arg(input).args(["-f", "rawvideo", "-pix_fmt", format, "-fps_mode", "passthrough", "pipe:1"]);
    spawn(decoder.stdout(Stdio::piped()))
}

/// Plays a recording in place of a game: every frame once, as fast as they are shown.
pub fn play(input: &Path, range: &Range, mailbox: &Mailbox, events: &Channel<Event>) -> Result<()> {
    let size = probe(input)?.size;
    let mut decoder = decode(input, range, "bgra")?;
    let mut frames = decoder.stdout.take().unwrap();
    // Let the window reach its final size, then give frame generation something to start from.
    std::thread::sleep(Duration::from_millis(1500));
    let mut repeat = 4;
    let mut frame = vec![0; size.0 as usize * size.1 as usize * 4];
    let mut more = frames.read_exact(&mut frame).is_ok();
    while more {
        match events.recv() {
            Ok(Event::Tick) if mailbox.is_idle() => {}
            Ok(Event::Close) | Err(_) => return Ok(()),
            Ok(_) => continue,
        }
        let content = Content { pixels: Pixels::Memory { size, bgra: frame.clone() }, release: None };
        let dst = [0, 0, size.0 as i32, size.1 as i32];
        let layer = Layer { content: Arc::new(content), src: [0.0, 0.0, 1.0, 1.0], dst, opaque: true };
        mailbox.show(Scene { size, layers: vec![layer] });
        if repeat > 0 {
            repeat -= 1;
        } else {
            more = frames.read_exact(&mut frame).is_ok();
        }
    }
    finish(decoder)?;
    // The last frames are still on their way.
    std::thread::sleep(Duration::from_secs(2));
    Ok(())
}

/// Runs a program on a screen that nobody sees and writes every frame it shows to a file. Returns
/// the number of frames.
fn capture(gpu: &Arc<Gpu>, command: Command, size: (u32, u32), output: &Path) -> Result<u32> {
    let options = compositor::Options {
        command,
        screen: size,
        // Only advertised: the program gets to continue when its last frame was taken.
        pace: compositor::Pace { refresh: 480_000, own_clock: false },
        formats: dmabuf::supported_formats(gpu),
        render_node: gpu.render_node,
        keymap: None,
    };
    let mailbox = Arc::new(Mailbox::default());
    let (events, receiver) = event_channel::channel();
    let screen = {
        let (mailbox, events) = (mailbox.clone(), events.clone());
        std::thread::spawn(move || compositor::run(options, mailbox, (events, receiver), Box::new(drop)))
    };

    let mut encoder = spawn(
        ffmpeg(&["-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{}x{}", size.0, size.1), "-r", "60"])
            .args(["-i", "pipe:0", "-c:v", "libx264rgb", "-preset", "ultrafast", "-crf", "4"])
            .arg(output)
            .stdin(Stdio::piped()),
    )?;
    let mut composer = Composer::new(gpu)?;
    let pool = DescriptorPool::new(gpu, MAX_LAYERS as u32, MAX_LAYERS as u32)?;
    let image = Image::new(gpu, size, vk::Format::R8G8B8A8_UNORM, true)?;
    let mut count = 0;
    while !screen.is_finished() {
        let _ = events.send(Event::Tick);
        let Some(scene) = mailbox.take_scene(Duration::from_millis(100)) else { continue };
        if scene.size != size {
            continue;
        }
        let mut flight = InFlight::default();
        let mut result = Ok(());
        // SAFETY: `run_once_after` waits, so nothing uses the pool any more.
        unsafe { gpu.device.reset_descriptor_pool(pool.pool, vk::DescriptorPoolResetFlags::empty())? };
        gpu.run_once_after(|cmd| {
            result = composer.record(cmd, pool.pool, &scene, &image, &mut flight);
            flight.waits.iter().map(|w| w.semaphore).collect()
        })?;
        result?;
        encoder.stdin.as_mut().unwrap().write_all(&image.download()?).context("writing the video")?;
        count += 1;
    }
    finish(encoder)?;
    screen.join().map_err(|_| anyhow!("internal error in the compositor"))??;
    Ok(count)
}

/// Writes the videos next to the recording: before, after, and both side by side. With frame
/// generation there is also one at half speed, because most players and sites stop at 60 fps.
pub fn compare(input: &Path, mode: &Mode, window: (u32, u32), range: &Range, generator: Option<Generator>) -> Result<()> {
    let info = probe(input)?;
    println!("{}x{} at {:.2} fps", info.size.0, info.size.1, info.fps);
    let gpu = Gpu::new(None)?;
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    // The name also goes into ffmpeg's filter language.
    let name: String = mode.name.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { ' ' }).collect();
    let name = match generator {
        Some(generator) => format!("{} + {}", name.trim(), generator.name()),
        None => name.trim().to_owned(),
    };
    let file = |what: &str| input.with_file_name(format!("{stem} - {what}.mp4"));
    let (before, after, both) = (file("before"), file(&name), file(&format!("before and {name}")));

    // What the desktop would do with a small picture.
    let plain = Mode::new("before", vec![EffectOptions::new("Bilinear", Scaling::FIT)]);
    println!("making the picture before");
    let (count, size) = convert(&gpu, input, &info, range, &plain, window, &before)?;
    println!("making the picture after");
    let mut fps = info.fps;
    if let Some(generator) = generator {
        fps *= 2.0;
        let raw = input.with_file_name(format!("{stem} - temporary.mkv"));
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("replay").arg(input.canonicalize()?).args(["--mode", &mode.name]);
        command.arg("--generator").arg(generator.to_possible_value().unwrap().get_name());
        command.args(["--window", &format!("{}x{}", size.0, size.1), "--start", &range.start.to_string()]);
        if let Some(duration) = range.duration {
            command.args(["--duration", &duration.to_string()]);
        }
        compositor::own_process_group(&mut command);
        let result = capture(&gpu, command, size, &raw).and_then(|captured| {
            // Between two frames of the game there is one generated frame. What comes earlier is
            // from before the start.
            let wanted = (count * 2).saturating_sub(1);
            let Some(skip) = captured.checked_sub(wanted) else {
                bail!("only {captured} of {wanted} frames were shown");
            };
            // The new rate counts from reading on: otherwise the first frame is as long as two.
            let mut encoder = ffmpeg(&["-r", &fps.to_string(), "-i"]);
            encoder.arg(&raw).arg("-vf");
            encoder.arg(format!("trim=start_frame={skip},setpts=PTS-STARTPTS,scale=out_color_matrix=bt709:out_range=tv"));
            encoder.args(["-r", &fps.to_string()]).args(H264).args(["-movflags", "+faststart"]).arg(&after);
            finish(spawn(&mut encoder)?)
        });
        let _ = std::fs::remove_file(&raw);
        result?;
    } else {
        convert(&gpu, input, &info, range, mode, size, &after)?;
    }

    println!("putting them side by side");
    let text = |t: &str, x: &str| {
        format!("drawtext=text='{t}':x={x}:y=h-text_h-h/40:fontsize=h/36:fontcolor=white:box=1:boxcolor=black@0.6:boxborderw=h/90")
    };
    let filter = |speed: f64| {
        let (w, h) = (size.0.next_multiple_of(2), size.1.next_multiple_of(2));
        let half = w / 4 * 2;
        format!(
            "[0]fps={fps},crop={half}:{h}:0:0[l];[1]scale={w}:{h}:flags=lanczos,crop={half}:{h}:{half}:0[r];\
             [l][r]hstack=shortest=1,drawbox=x=iw/2-1:y=0:w=2:h=ih:color=white:t=fill,{},{},setpts=PTS/{speed}",
            text(&format!("Before, {:.0} fps", info.fps), "w/2-text_w-h/40"),
            text(&format!("{name}, {fps:.0} fps"), "w/2+h/40"),
        )
    };
    let mut outputs = vec![(both, 1.0)];
    if generator.is_some() {
        outputs.push((file(&format!("before and {name}, half speed")), 0.5));
    }
    for (path, speed) in &outputs {
        let mut join = ffmpeg(&["-i"]);
        join.arg(&before).arg("-i").arg(&after).args(["-filter_complex", &filter(*speed)]);
        join.args(["-r", &(fps * speed).to_string()]).args(H264).args(["-movflags", "+faststart"]).arg(path);
        finish(spawn(&mut join)?)?;
    }
    for path in [&before, &after].into_iter().chain(outputs.iter().map(|o| &o.0)) {
        println!("{}", path.display());
    }
    Ok(())
}
