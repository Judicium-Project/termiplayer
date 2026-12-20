use std::{
    env,
    error::Error,
    fs::File,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};

use rodio::{Decoder, OutputStream, Sink};

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

const FPS: u64 = 60;
const RENDER_SCALE: f64 = 1.00;
const CHANNEL_LEVELS: u16 = 32;
const SEEK_SECONDS: u64 = 5;
const DEFAULT_FFMPEG: &str =
    r"C:\Program Files\ffmpeg\ffmpeg-7.1.1-essentials_build\bin\ffmpeg.exe";

struct TerminalGuard;

impl TerminalGuard {
    fn new() -> io::Result<Self> {
        terminal::enable_raw_mode()?;

        execute!(
            io::stdout(),
            EnterAlternateScreen,
            cursor::Hide
        )?;

        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();

        let _ = stdout.write_all(
            b"\x1b[?2026l\x1b[0m"
        );

        let _ = execute!(
            stdout,
            LeaveAlternateScreen,
            cursor::Show
        );

        let _ = terminal::disable_raw_mode();
    }
}

struct TimerGuard;

impl TimerGuard {
    fn new() -> Self {
        unsafe {
            timeBeginPeriod(1);
        }

        Self
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        unsafe {
            timeEndPeriod(1);
        }
    }
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Default)]
struct ColorState {
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
}

fn scaled_dimensions(
    terminal_width: u16,
    terminal_height: u16,
) -> (usize, usize) {
    let usable_height =
        terminal_height.saturating_sub(2) as usize;

    let width = (
        terminal_width as f64 * RENDER_SCALE
    )
    .round() as usize;

    let height = (
        usable_height as f64 * RENDER_SCALE
    )
    .round() as usize;

    (width.max(1), height.max(1))
}

fn push_number(output: &mut Vec<u8>, mut value: usize) {
    let mut buffer = [0u8; 20];
    let mut index = buffer.len();

    loop {
        index -= 1;

        buffer[index] =
            b'0' + (value % 10) as u8;

        value /= 10;

        if value == 0 {
            break;
        }
    }

    output.extend_from_slice(&buffer[index..]);
}

fn quantize(value: u8) -> u8 {
    let levels = CHANNEL_LEVELS - 1;

    let index =
        (value as u16 * levels + 127) / 255;

    ((index * 255 + levels / 2) / levels) as u8
}

fn push_rgb(output: &mut Vec<u8>, rgb: [u8; 3]) {
    push_number(output, rgb[0] as usize);
    output.push(b';');

    push_number(output, rgb[1] as usize);
    output.push(b';');

    push_number(output, rgb[2] as usize);
}

fn push_color_changes(
    output: &mut Vec<u8>,
    foreground: [u8; 3],
    background: [u8; 3],
    state: &mut ColorState,
) {
    let foreground_changed =
        state.foreground != Some(foreground);

    let background_changed =
        state.background != Some(background);

    if !foreground_changed && !background_changed {
        return;
    }

    output.extend_from_slice(b"\x1b[");

    if foreground_changed {
        output.extend_from_slice(b"38;2;");
        push_rgb(output, foreground);
    }

    if foreground_changed && background_changed {
        output.push(b';');
    }

    if background_changed {
        output.extend_from_slice(b"48;2;");
        push_rgb(output, background);
    }

    output.push(b'm');

    state.foreground = Some(foreground);
    state.background = Some(background);
}

fn push_cursor(
    output: &mut Vec<u8>,
    row: usize,
    column: usize,
) {
    output.extend_from_slice(b"\x1b[");

    push_number(output, row);

    output.push(b';');

    push_number(output, column);

    output.push(b'H');
}

fn format_time(time: Duration) -> String {
    let seconds = time.as_secs();

    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;

    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn append_ui(
    output: &mut Vec<u8>,
    terminal_width: u16,
    terminal_height: u16,
    position: Duration,
    duration: Option<Duration>,
    fps: u64,
    paused: bool,
    volume: f32,
) {
    let elapsed = format_time(position);

    let total = duration
        .map(format_time)
        .unwrap_or_else(|| "--:--".to_string());
    let progress_row =
        terminal_height.saturating_sub(1) as usize;

    push_cursor(output, progress_row, 1);

    output.extend_from_slice(b"\x1b[0m\x1b[2K");

    output.extend_from_slice(elapsed.as_bytes());
    output.extend_from_slice(b" [");

    let fixed_width =
        elapsed.len() + total.len() + 4;

    let bar_width = (
        terminal_width as usize
    )
    .saturating_sub(fixed_width)
    .max(1);

    let ratio = match duration {
        Some(total) if !total.is_zero() => {
            (
                position.as_secs_f64()
                / total.as_secs_f64()
            )
            .clamp(0.0, 1.0)
        }

        _ => 0.0,
    };

    let filled = (
        ratio * bar_width as f64
    )
    .round() as usize;

    for index in 0..bar_width {
        output.push(
            if index < filled {
                b'='
            } else {
                b'-'
            }
        );
    }

    output.extend_from_slice(b"] ");
    output.extend_from_slice(total.as_bytes());
    push_cursor(
        output,
        terminal_height as usize,
        1,
    );

    output.extend_from_slice(b"\x1b[0m\x1b[2K");

    let status = format!(
        " TERMIPLAYER | {fps} FPS | VOL {:3}% | {} | LEFT/RIGHT: 5s | UP/DOWN: VOL | Q: QUIT",
        (volume * 100.0) as u32,
        if paused {
            "PAUSED"
        } else {
            "PLAYING"
        }
    );

    let visible_length =
        status.len().min(terminal_width as usize);

    output.extend_from_slice(
        &status.as_bytes()[..visible_length]
    );
}

fn render_ui(
    output: &mut Vec<u8>,
    terminal_width: u16,
    terminal_height: u16,
    position: Duration,
    duration: Option<Duration>,
    fps: u64,
    paused: bool,
    volume: f32,
) {
    output.clear();

    output.extend_from_slice(b"\x1b[?2026h");

    append_ui(
        output,
        terminal_width,
        terminal_height,
        position,
        duration,
        fps,
        paused,
        volume,
    );

    output.extend_from_slice(
        b"\x1b[0m\x1b[?2026l"
    );
}

fn render_frame(
    frame: &[u8],
    width: usize,
    height: usize,
    previous: &mut [[u8; 6]],
    previous_valid: &mut bool,
    output: &mut Vec<u8>,
    terminal_width: u16,
    terminal_height: u16,
    position: Duration,
    duration: Option<Duration>,
    fps: u64,
    paused: bool,
    volume: f32,
) {
    output.clear();

    output.extend_from_slice(b"\x1b[?2026h");

    let usable_height =
        terminal_height.saturating_sub(2) as usize;

    let x_offset =
        (terminal_width as usize).saturating_sub(width) / 2;

    let y_offset =
        usable_height.saturating_sub(height) / 2;

    let mut color_state = ColorState::default();

    for y in 0..height {
        let mut inside_run = false;

        for x in 0..width {
            let top = (y * 2 * width + x) * 3;

            let bottom =
                ((y * 2 + 1) * width + x) * 3;

            let current = [
                quantize(frame[top]),
                quantize(frame[top + 1]),
                quantize(frame[top + 2]),

                quantize(frame[bottom]),
                quantize(frame[bottom + 1]),
                quantize(frame[bottom + 2]),
            ];

            let index = y * width + x;

            let changed =
                !*previous_valid
                || previous[index] != current;

            if !changed {
                inside_run = false;
                continue;
            }

            if !inside_run {
                push_cursor(
                    output,
                    y + 1 + y_offset,
                    x + 1 + x_offset,
                );

                inside_run = true;
            }

            let foreground = [
                current[0],
                current[1],
                current[2],
            ];

            let background = [
                current[3],
                current[4],
                current[5],
            ];

            push_color_changes(
                output,
                foreground,
                background,
                &mut color_state,
            );

            output.extend_from_slice(b"\xE2\x96\x80");

            previous[index] = current;
        }
    }

    *previous_valid = true;

    output.extend_from_slice(b"\x1b[0m");

    append_ui(
        output,
        terminal_width,
        terminal_height,
        position,
        duration,
        fps,
        paused,
        volume,
    );

    output.extend_from_slice(
        b"\x1b[0m\x1b[?2026l"
    );
}

fn checked_frame_size(
    width: usize,
    height: usize,
) -> Result<usize, Box<dyn Error>> {
    width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(6))
        .ok_or_else(|| "Frame dimensions are too large".into())
}

fn probe_duration(
    ffmpeg: &Path,
    media: &Path,
) -> Option<Duration> {
    let ffprobe =
        ffmpeg.with_file_name("ffprobe.exe");

    let result = Command::new(ffprobe)
        .args([
            "-v", "error",
            "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(media)
        .output()
        .ok()?;

    if !result.status.success() {
        return None;
    }

    let seconds = String::from_utf8_lossy(
        &result.stdout
    )
    .trim()
    .parse::<f64>()
    .ok()?;

    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }

    Some(Duration::from_secs_f64(seconds))
}

fn start_video(
    ffmpeg: &Path,
    media: &Path,
    position: Duration,
    width: usize,
    height: usize,
) -> io::Result<(Child, ChildStdout)> {
    let filter = format!(
        "scale={width}:{}:flags=fast_bilinear,fps={FPS}",
        height * 2
    );

    let mut child = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel", "error",
            "-nostdin",
            "-ss",
        ])
        .arg(format!(
            "{:.6}",
            position.as_secs_f64()
        ))
        .arg("-i")
        .arg(media)
        .args([
            "-an",
            "-sn",
            "-dn",
            "-vf",
        ])
        .arg(filter)
        .args([
            "-f", "rawvideo",
            "-pix_fmt", "rgb24",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let stdout = child.stdout.take().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Other,
            "Could not open FFmpeg output",
        )
    })?;

    Ok((child, stdout))
}

fn stop_decoder(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn seek_to(
    position: Duration,
    audio: &Sink,
    paused: bool,
    ffmpeg: &Path,
    media: &Path,
    width: usize,
    height: usize,
    decoder: &mut Child,
    video_output: &mut ChildStdout,
    segment_start: &mut Duration,
    next_frame_index: &mut u64,
    previous_valid: &mut bool,
) -> Result<(), Box<dyn Error>> {
    audio.pause();

    audio.try_seek(position)?;

    stop_decoder(decoder);

    let (new_decoder, new_output) = start_video(
        ffmpeg,
        media,
        position,
        width,
        height,
    )?;

    *decoder = new_decoder;
    *video_output = new_output;

    *segment_start = position;
    *next_frame_index = 0;
    *previous_valid = false;

    if !paused {
        audio.play();
    }

    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let _timer = TimerGuard::new();

    let media = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("Usage: termiplayer <video-file>")?;

    let ffmpeg = env::var_os("TERMIPLAYER_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_FFMPEG));

    if !ffmpeg.is_file() {
        return Err(format!(
            "FFmpeg not found: {}",
            ffmpeg.display()
        ).into());
    }

    let version = Command::new(&ffmpeg)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;

    if !version.success() {
        return Err("FFmpeg failed to start".into());
    }

    let duration = probe_duration(&ffmpeg, &media);
    let audio_path = env::temp_dir().join(
        format!(
            "termiplayer_{}.wav",
            std::process::id()
        )
    );

    let _temp_audio = TempFile(audio_path.clone());

    let audio_status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel", "error",
            "-nostdin",
            "-i",
        ])
        .arg(&media)
        .args([
            "-map", "0:a:0",
            "-vn",
            "-c:a", "pcm_s16le",
            "-ar", "44100",
            "-ac", "2",
        ])
        .arg(&audio_path)
        .status()?;

    if !audio_status.success() {
        return Err(
            "Audio extraction failed or no audio stream exists".into()
        );
    }

    let (_audio_stream, audio_handle) =
        OutputStream::try_default()?;

    let audio = Sink::try_new(&audio_handle)?;

    let audio_file = File::open(&audio_path)?;

    let audio_source = Decoder::new(
        BufReader::new(audio_file)
    )?;

    audio.append(audio_source);
    audio.set_volume(0.8);
    audio.pause();

    let (mut terminal_width, mut terminal_height) =
        terminal::size()?;

    if terminal_width == 0 || terminal_height < 3 {
        return Err("Terminal is too small".into());
    }

    let (mut width, mut height) =
        scaled_dimensions(
            terminal_width,
            terminal_height,
        );

    let mut frame = vec![
        0u8;
        checked_frame_size(width, height)?
    ];

    let mut previous = vec![
        [0u8; 6];
        width * height
    ];

    let mut previous_valid = false;

    let (mut decoder, mut video_output) = start_video(
        &ffmpeg,
        &media,
        Duration::ZERO,
        width,
        height,
    )?;

    let _terminal = TerminalGuard::new()?;

    let stdout_handle = io::stdout();
    let mut stdout = stdout_handle.lock();

    stdout.write_all(b"\x1b[2J\x1b[H")?;
    stdout.flush()?;

    let mut output = Vec::with_capacity(
        width * height * 48
    );

    let mut paused = false;
    let mut running = true;

    let mut volume = 0.8f32;

    let mut segment_start = Duration::ZERO;
    let mut next_frame_index = 0u64;

    let mut fps_counter = 0u64;
    let mut actual_fps = 0u64;

    let mut fps_timer = Instant::now();

    audio.play();

    while running {
        let (new_width, new_height) = terminal::size()?;

        if new_width != terminal_width
            || new_height != terminal_height
        {
            if new_width == 0 || new_height < 3 {
                thread::sleep(Duration::from_millis(20));
                continue;
            }

            let position = audio.get_pos();

            let (new_render_width, new_render_height) =
                scaled_dimensions(
                    new_width,
                    new_height,
                );

            width = new_render_width;
            height = new_render_height;

            seek_to(
                position,
                &audio,
                paused,
                &ffmpeg,
                &media,
                width,
                height,
                &mut decoder,
                &mut video_output,
                &mut segment_start,
                &mut next_frame_index,
                &mut previous_valid,
            )?;

            terminal_width = new_width;
            terminal_height = new_height;

            frame = vec![
                0u8;
                checked_frame_size(width, height)?
            ];

            previous = vec![
                [0u8; 6];
                width * height
            ];

            stdout.write_all(b"\x1b[2J\x1b[H")?;
            stdout.flush()?;
        }

        let mut seek_delta = 0i64;
        let mut seek_absolute: Option<Duration> = None;

        while event::poll(Duration::ZERO)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Release {
                    continue;
                }

                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => {
                        running = false;
                    }

                    KeyCode::Char(' ') => {
                        paused = !paused;

                        if paused {
                            audio.pause();
                        } else {
                            audio.play();
                        }
                    }

                    KeyCode::Left => {
                        seek_delta =
                            seek_delta.saturating_sub(
                                SEEK_SECONDS as i64
                            );
                    }

                    KeyCode::Right => {
                        seek_delta =
                            seek_delta.saturating_add(
                                SEEK_SECONDS as i64
                            );
                    }

                    KeyCode::Home => {
                        seek_absolute = Some(
                            Duration::ZERO
                        );
                    }

                    KeyCode::End => {
                        seek_absolute = Some(
                            duration.unwrap_or_else(|| {
                                audio.get_pos().saturating_add(
                                    Duration::from_secs(
                                        SEEK_SECONDS
                                    )
                                )
                            })
                        );
                    }

                    KeyCode::Up => {
                        volume = (volume + 0.05).min(1.0);
                        audio.set_volume(volume);
                    }

                    KeyCode::Down => {
                        volume = (volume - 0.05).max(0.0);
                        audio.set_volume(volume);
                    }

                    KeyCode::Char('+')
                    | KeyCode::Char('=') => {
                        volume = (volume + 0.05).min(1.0);
                        audio.set_volume(volume);
                    }

                    KeyCode::Char('-') => {
                        volume = (volume - 0.05).max(0.0);
                        audio.set_volume(volume);
                    }

                    _ => {}
                }
            }
        }

        if !running {
            break;
        }

        if seek_absolute.is_some() || seek_delta != 0 {
            let current = audio.get_pos();

            let mut target = if let Some(position) = seek_absolute {
                position
            } else if seek_delta < 0 {
                current.saturating_sub(
                    Duration::from_secs(
                        seek_delta.unsigned_abs()
                    )
                )
            } else {
                current.saturating_add(
                    Duration::from_secs(
                        seek_delta as u64
                    )
                )
            };

            if let Some(total) = duration {
                let maximum = total.saturating_sub(
                    Duration::from_millis(100)
                );

                target = target.min(maximum);
            }

            seek_to(
                target,
                &audio,
                paused,
                &ffmpeg,
                &media,
                width,
                height,
                &mut decoder,
                &mut video_output,
                &mut segment_start,
                &mut next_frame_index,
                &mut previous_valid,
            )?;
        }

        let position = audio.get_pos();

        if paused {
            render_ui(
                &mut output,
                terminal_width,
                terminal_height,
                position,
                duration,
                actual_fps,
                true,
                volume,
            );

            stdout.write_all(&output)?;
            stdout.flush()?;

            thread::sleep(Duration::from_millis(50));
            continue;
        }

        if let Some(total) = duration {
            if position >= total {
                break;
            }
        }
        let relative_position =
            position.saturating_sub(segment_start);

        let target_frame = (
            relative_position.as_secs_f64()
            * FPS as f64
        )
        .floor() as u64;

        if next_frame_index > target_frame {
            thread::sleep(Duration::from_millis(1));
            continue;
        }

        while next_frame_index < target_frame {
            if video_output.read_exact(&mut frame).is_err() {
                running = false;
                break;
            }

            next_frame_index += 1;
        }

        if !running {
            break;
        }

        if video_output.read_exact(&mut frame).is_err() {
            break;
        }

        next_frame_index += 1;

        fps_counter += 1;

        if fps_timer.elapsed() >= Duration::from_secs(1) {
            actual_fps = fps_counter;
            fps_counter = 0;
            fps_timer = Instant::now();
        }

        render_frame(
            &frame,
            width,
            height,
            &mut previous,
            &mut previous_valid,
            &mut output,
            terminal_width,
            terminal_height,
            audio.get_pos(),
            duration,
            actual_fps,
            false,
            volume,
        );

        stdout.write_all(&output)?;
        stdout.flush()?;
    }

    audio.stop();
    stop_decoder(&mut decoder);

    Ok(())
}
