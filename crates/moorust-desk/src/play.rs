//! The media player: the music files of a folder, one after the other.
//!
//! A thread decodes (symphonia: MP3, OGG/Vorbis, FLAC, WAV) and writes to the sound card;
//! the window only shows where it is and tells it what to do.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag};
use symphonia::core::units::{Time, TimeBase, Timestamp};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::ui::{self, Rect};

const AUDIO: [&str; 5] = ["mp3", "ogg", "oga", "flac", "wav"];
const VIDEO: [&str; 8] = ["mp4", "mkv", "webm", "avi", "mov", "m4v", "mpg", "mpeg"];
const W: i32 = 560;
const H: i32 = 420;
/// Where the list of the folder's files starts.
const LIST: i32 = 214;
const ROW: i32 = 24;

fn extension(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub fn is_audio(name: &str) -> bool {
    AUDIO.contains(&extension(name).as_str())
}

pub fn is_video(name: &str) -> bool {
    VIDEO.contains(&extension(name).as_str())
}

/// What the window and the playing thread share.
#[derive(Default)]
struct Shared {
    /// Which file is meant; a thread for another one stops.
    file: u64,
    playing: bool,
    pos: f64,
    len: f64,
    seek: Option<f64>,
    /// Percent.
    volume: u32,
    ended: bool,
    error: String,
    title: String,
    artist: String,
}

type Link = Arc<Mutex<Shared>>;

fn seconds(base: Option<TimeBase>, rate: u32, ts: Timestamp) -> f64 {
    match base {
        Some(b) => ts.get() as f64 * b.numer.get() as f64 / b.denom.get() as f64,
        None => ts.get() as f64 / rate.max(1) as f64,
    }
}

/// Brings decoded audio to 48 kHz stereo: linear interpolation, carried over between
/// pieces so that there are no clicks at their edges.
struct Resampler {
    step: f64,
    phase: f64,
    last: [f32; 2],
}

impl Resampler {
    fn new(rate: u32) -> Resampler {
        Resampler { step: rate as f64 / moorust_sound::RATE as f64, phase: 0.0, last: [0.0; 2] }
    }

    /// `frames` is interleaved stereo; the result too.
    fn run(&mut self, frames: &[f32]) -> Vec<f32> {
        let n = frames.len() / 2;
        if n == 0 {
            return Vec::new();
        }
        let at = |i: usize| if i == 0 { self.last } else { [frames[(i - 1) * 2], frames[(i - 1) * 2 + 1]] };
        let mut out = Vec::with_capacity((n as f64 / self.step) as usize * 2 + 4);
        while self.phase + 1.0 <= n as f64 {
            let i = self.phase as usize;
            let f = (self.phase - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            out.push(a[0] + (b[0] - a[0]) * f);
            out.push(a[1] + (b[1] - a[1]) * f);
            self.phase += self.step;
        }
        self.phase -= n as f64;
        self.last = [frames[(n - 1) * 2], frames[(n - 1) * 2 + 1]];
        out
    }
}

/// Any channel layout to stereo: mono is doubled, more channels keep the first two.
fn stereo(samples: &[f32], channels: usize) -> Vec<f32> {
    match channels {
        0 => Vec::new(),
        1 => samples.iter().flat_map(|&s| [s, s]).collect(),
        2 => samples.to_vec(),
        n => samples.chunks_exact(n).flat_map(|f| [f[0], f[1]]).collect(),
    }
}

/// Decode a whole file to 48 kHz stereo (for the tests).
#[cfg(test)]
fn decode_all(path: &Path) -> Result<Vec<i16>, String> {
    let mut out = Vec::new();
    let mut d = Decoding::open(path)?;
    while let Some(chunk) = d.next()? {
        out.extend(chunk.iter().map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16));
    }
    Ok(out)
}

struct Decoding {
    format: Box<dyn symphonia::core::formats::FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    track: u32,
    base: Option<TimeBase>,
    rate: u32,
    resampler: Resampler,
    len: f64,
    pos: f64,
    title: String,
    artist: String,
}

impl Decoding {
    fn open(path: &Path) -> Result<Decoding, String> {
        let file = File::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let source = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        hint.with_extension(&extension(&path.to_string_lossy()));
        let mut format = symphonia::default::get_probe()
            .probe(&hint, source, FormatOptions::default(), MetadataOptions::default())
            .map_err(|e| format!("not a sound file this player knows: {}", e))?;
        let (mut title, mut artist) = (String::new(), String::new());
        if let Some(revision) = format.metadata().skip_to_latest() {
            for tag in &revision.media.tags {
                match &tag.std {
                    Some(StandardTag::TrackTitle(t)) => title = t.to_string(),
                    Some(StandardTag::Artist(a)) => artist = a.to_string(),
                    _ => {}
                }
            }
        }
        let track = format.default_track(TrackType::Audio).ok_or("no sound in this file")?;
        let params = track.codec_params.as_ref().and_then(|p| p.audio()).ok_or("no sound in this file")?.clone();
        let rate = params.sample_rate.unwrap_or(44100);
        let len = track.num_frames.map_or(0.0, |n| n as f64 / rate as f64);
        let (id, base) = (track.id, track.time_base);
        let decoder = symphonia::default::get_codecs().make_audio_decoder(&params, &AudioDecoderOptions::default()).map_err(|e| format!("cannot decode this file: {}", e))?;
        Ok(Decoding { format, decoder, track: id, base, rate, resampler: Resampler::new(rate), len, pos: 0.0, title, artist })
    }

    /// The next piece, as interleaved 48 kHz stereo; None at the end.
    fn next(&mut self) -> Result<Option<Vec<f32>>, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(None),
                Err(Error::IoError(_)) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            if packet.track_id != self.track {
                continue;
            }
            self.pos = seconds(self.base, self.rate, packet.pts);
            match self.decoder.decode(&packet) {
                Ok(buffer) => {
                    let channels = buffer.spec().channels().count();
                    let mut samples = vec![0f32; buffer.samples_interleaved()];
                    buffer.copy_to_slice_interleaved(&mut samples);
                    return Ok(Some(self.resampler.run(&stereo(&samples, channels))));
                }
                // A damaged packet: skip it.
                Err(Error::DecodeError(_)) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn seek(&mut self, to: f64) {
        let Some(time) = Time::try_from_secs_f64(to.max(0.0)) else { return };
        if let Ok(done) = self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track) }) {
            self.pos = seconds(self.base, self.rate, done.actual_ts);
        }
        self.decoder.reset();
    }
}

/// The card is held by one player at a time; the last file's thread may still be letting go.
fn output() -> Result<moorust_sound::Output, String> {
    let mut last = String::new();
    for _ in 0..20 {
        match moorust_sound::Output::open() {
            Ok(p) => return Ok(p),
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("no sound card: {}", last))
}

fn play_file(path: PathBuf, file: u64, link: Link) {
    let fail = |e: String| {
        let mut s = link.lock().unwrap();
        if s.file == file {
            (s.error, s.playing) = (e, false);
        }
    };
    let mut d = match Decoding::open(&path) {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    {
        let mut s = link.lock().unwrap();
        (s.len, s.title, s.artist) = (d.len, d.title.clone(), d.artist.clone());
    }
    let mut pcm = match output() {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let mut running = false;
    loop {
        let (playing, seek, volume) = {
            let mut s = link.lock().unwrap();
            if s.file != file {
                pcm.stop();
                return;
            }
            s.pos = d.pos;
            (s.playing, s.seek.take(), s.volume)
        };
        if let Some(to) = seek {
            if running {
                pcm.stop();
                running = false;
            }
            d.seek(to);
            link.lock().unwrap().pos = d.pos;
        }
        if !playing {
            if running {
                pcm.stop();
                running = false;
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if !running {
            if let Err(e) = pcm.start() {
                return fail(e.to_string());
            }
            running = true;
        }
        match d.next() {
            Ok(Some(chunk)) => {
                // A gentle curve: half way on the slider is a quarter of the power.
                let gain = (volume as f32 / 100.0).powi(2);
                let samples: Vec<i16> = chunk.iter().map(|&s| ((s * gain).clamp(-1.0, 1.0) * 32767.0) as i16).collect();
                if let Err(e) = pcm.write(&samples) {
                    return fail(e.to_string());
                }
            }
            Ok(None) => {
                pcm.drain();
                let mut s = link.lock().unwrap();
                if s.file == file {
                    (s.ended, s.pos) = (true, s.len);
                }
                return;
            }
            Err(e) => return fail(e),
        }
    }
}

pub struct Player {
    files: Vec<PathBuf>,
    at: usize,
    link: Link,
    message: String,
    /// What was shown last, to draw again only when it changes.
    shown: (u64, bool, String),
    top: usize,
    size: (i32, i32),
    dragging: Option<Drag>,
}

#[derive(Clone, Copy)]
enum Drag {
    Seek,
    Volume,
}

fn time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The sound files next to `path` (or in it, if it is a folder), by name.
fn around(path: &Path) -> (Vec<PathBuf>, usize) {
    let (folder, wanted) = if path.is_dir() { (path.to_path_buf(), None) } else { (path.parent().unwrap_or(Path::new("/")).to_path_buf(), Some(path.to_path_buf())) };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).map(|l| l.flatten().map(|e| e.path()).filter(|p| p.is_file() && is_audio(&p.to_string_lossy())).collect()).unwrap_or_default();
    files.sort();
    let at = wanted.and_then(|w| files.iter().position(|f| f.file_name() == w.file_name())).unwrap_or(0);
    (files, at)
}

impl Player {
    pub fn new(path: Option<&str>) -> Player {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let start = Path::new(path.unwrap_or(&home));
        let mut message = String::new();
        if path.is_some_and(is_video) {
            message = "Video is not supported yet: MP3, OGG, FLAC and WAV play here.".into();
        }
        let music = Path::new(&home).join("Music");
        let (files, at) = if path.is_none() && music.is_dir() { around(&music) } else { around(start) };
        if files.is_empty() && message.is_empty() {
            message = "No music here. Open an MP3, OGG, FLAC or WAV file from the file explorer.".into();
        }
        let link = Arc::new(Mutex::new(Shared { volume: 80, ..Default::default() }));
        let mut p = Player { files, at, link, message, shown: (0, false, String::new()), top: 0, size: (W, H), dragging: None };
        // Opened with a file: play it at once.
        if path.is_some_and(is_audio) && !p.files.is_empty() {
            p.start(p.at);
        }
        p
    }

    fn start(&mut self, at: usize) {
        let Some(path) = self.files.get(at).cloned() else { return };
        self.at = at;
        let file = {
            let mut s = self.link.lock().unwrap();
            s.file += 1;
            (s.playing, s.pos, s.len, s.ended, s.seek) = (true, 0.0, 0.0, false, None);
            (s.error, s.title, s.artist) = (String::new(), String::new(), String::new());
            s.file
        };
        self.message.clear();
        let link = self.link.clone();
        std::thread::spawn(move || play_file(path, file, link));
        self.keep_in_view();
    }

    fn toggle(&mut self) {
        let started = self.link.lock().unwrap().file > 0;
        if !started || self.link.lock().unwrap().ended {
            let at = self.at;
            return self.start(at);
        }
        let mut s = self.link.lock().unwrap();
        s.playing = !s.playing;
    }

    fn step(&mut self, by: isize) {
        if !self.files.is_empty() {
            let at = (self.at as isize + by).rem_euclid(self.files.len() as isize) as usize;
            self.start(at);
        }
    }

    fn seek_by(&mut self, by: f64) {
        let mut s = self.link.lock().unwrap();
        if s.file > 0 {
            let to = (s.pos + by).clamp(0.0, s.len.max(0.0));
            s.seek = Some(to);
            s.pos = to;
        }
    }

    fn volume_by(&mut self, by: i32) {
        let mut s = self.link.lock().unwrap();
        s.volume = (s.volume as i32 + by).clamp(0, 100) as u32;
    }

    fn rows(&self) -> usize {
        ((self.size.1 - LIST - 10) / ROW).max(1) as usize
    }

    fn keep_in_view(&mut self) {
        let rows = self.rows();
        if self.at < self.top {
            self.top = self.at;
        } else if self.at >= self.top + rows {
            self.top = self.at + 1 - rows;
        }
    }

    fn seek_bar(&self) -> Rect {
        Rect { x: 24, y: 112, w: self.size.0 - 48, h: 8 }
    }

    fn volume_bar(&self) -> Rect {
        Rect { x: self.size.0 - 134, y: 163, w: 110, h: 6 }
    }

    /// Previous, play/pause, next: centres and radii.
    fn controls(&self) -> [(i32, i32, i32); 3] {
        let (cx, cy) = (self.size.0 / 2, 166);
        [(cx - 58, cy, 18), (cx, cy, 26), (cx + 58, cy, 18)]
    }

    fn drag(&mut self, kind: Drag, x: i32) {
        match kind {
            Drag::Seek => {
                let r = self.seek_bar();
                let mut s = self.link.lock().unwrap();
                if s.file > 0 && s.len > 0.0 {
                    let to = (x - r.x).clamp(0, r.w) as f64 / r.w as f64 * s.len;
                    (s.seek, s.pos) = (Some(to), to);
                }
            }
            Drag::Volume => {
                let r = self.volume_bar();
                self.link.lock().unwrap().volume = ((x - r.x).clamp(0, r.w) * 100 / r.w) as u32;
            }
        }
    }
}

impl App for Player {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.size = (w.max(420), h.max(300));
        self.keep_in_view();
    }

    fn title(&self) -> String {
        match self.files.get(self.at).and_then(|p| p.file_name()) {
            Some(n) => format!("{} - Media player", n.to_string_lossy()),
            None => "Media player".into(),
        }
    }

    fn draw(&mut self, c: &mut Canvas) {
        let (pos, len, playing, volume, error, title, artist) = {
            let s = self.link.lock().unwrap();
            (s.pos, s.len, s.playing && !s.ended, s.volume, s.error.clone(), s.title.clone(), s.artist.clone())
        };
        c.fill(0, 0, c.w, c.h, ui::BACK);
        // Cover: a note on a green square.
        c.round(24, 20, 72, 72, 8, ui::ACCENT);
        c.circle(50, 70, 9, 0xffffff);
        c.fill(57, 34, 4, 37, 0xffffff);
        c.fill(57, 34, 18, 4, 0xffffff);
        c.fill(71, 34, 4, 26, 0xffffff);
        c.circle(66, 61, 7, 0xffffff);
        let name = self.files.get(self.at).and_then(|p| p.file_stem()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let room = ((c.w - 120) / glyph_w()).max(0) as usize;
        let heading = if title.is_empty() { name } else { title };
        for (k, line) in [&heading, &artist].iter().enumerate() {
            let text = ui::clip(line, room);
            c.text(112, 34 + k as i32 * 22, &text, if k == 0 { ui::TEXT } else { ui::DIM });
            if k == 0 {
                // Bold by drawing twice.
                c.text(113, 34, &text, ui::TEXT);
            }
        }
        let count = if self.files.is_empty() { String::new() } else { format!("{} of {}", self.at + 1, self.files.len()) };
        c.text(112, 78, &count, ui::DIM);
        // Seek bar with the time on either side.
        let r = self.seek_bar();
        c.round(r.x, r.y, r.w, r.h, 4, ui::FIELD);
        let done = if len > 0.0 { ((pos / len).clamp(0.0, 1.0) * r.w as f64) as i32 } else { 0 };
        c.round(r.x, r.y, done.max(8), r.h, 4, ui::ACCENT);
        c.circle(r.x + done, r.y + r.h / 2, 7, 0xdadada);
        c.text(r.x, r.y + 14, &time(pos), ui::DIM);
        let total = if len > 0.0 { time(len) } else { "--:--".into() };
        c.text(r.x + r.w - total.len() as i32 * glyph_w(), r.y + 14, &total, ui::DIM);
        // Previous, play or pause, next.
        let [prev, main, next] = self.controls();
        c.circle(main.0, main.1, main.2, ui::ACCENT);
        if playing {
            c.fill(main.0 - 8, main.1 - 10, 6, 20, 0xffffff);
            c.fill(main.0 + 2, main.1 - 10, 6, 20, 0xffffff);
        } else {
            // A triangle pointing right, a little right of centre so that it looks centred.
            for k in 0..21 {
                let half = if k <= 10 { k } else { 20 - k };
                c.fill(main.0 - 6, main.1 - 10 + k, half * 17 / 10 + 1, 1, 0xffffff);
            }
        }
        for (b, back) in [(prev, true), (next, false)] {
            c.circle(b.0, b.1, b.2, ui::BUTTON);
            let dir = if back { -1 } else { 1 };
            for k in 0..12 {
                let half = if k < 6 { k } else { 11 - k };
                let w = half + 1;
                let x = if back { b.0 + 3 - w } else { b.0 - 4 };
                c.fill(x, b.1 - 6 + k, w, 1, ui::TEXT);
            }
            c.fill(b.0 + dir * 5 - if back { 1 } else { 0 }, b.1 - 6, 2, 12, ui::TEXT);
        }
        // Volume: a speaker and a slider.
        let v = self.volume_bar();
        let sx = v.x - 26;
        c.fill(sx, v.y - 3, 4, 8, ui::DIM);
        for k in 0..6 {
            c.fill(sx + 4 + k, v.y - 3 - k, 1, 8 + 2 * k, ui::DIM);
        }
        c.round(v.x, v.y, v.w, v.h, 3, ui::FIELD);
        let level = v.w * volume as i32 / 100;
        c.round(v.x, v.y, level.max(6), v.h, 3, ui::ACCENT);
        c.circle(v.x + level, v.y + v.h / 2, 6, 0xdadada);
        // The folder's files.
        c.fill(0, LIST - 12, c.w, 1, ui::BORDER);
        let rows = self.rows();
        let room = ((c.w - 48) / glyph_w()).max(0) as usize;
        for (k, f) in self.files.iter().enumerate().skip(self.top).take(rows) {
            let y = LIST + (k - self.top) as i32 * ROW;
            if k == self.at {
                c.round(8, y, c.w - 16, ROW - 2, 4, ui::SELECT);
            }
            let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            c.text(16, y + (ROW - GLYPH_H) / 2 - 1, &ui::clip(&format!("{:>2}  {}", k + 1, name), room), if k == self.at { 0xffffff } else { ui::TEXT });
        }
        let note = if !error.is_empty() { error } else { self.message.clone() };
        if !note.is_empty() {
            let y = if self.files.is_empty() { LIST } else { c.h - 24 };
            c.fill(0, y - 4, c.w, 24, ui::BACK);
            c.text(16, y, &ui::clip(&note, ((c.w - 32) / glyph_w()).max(0) as usize), ui::NOTE);
        }
        self.shown = (pos as u64, playing, String::new());
    }

    fn key(&mut self, p: Press) {
        match p.code {
            // Space, Enter, and the play and pause keys of keyboards and earbuds.
            57 | 28 | 164 | 200 | 201 => self.toggle(),
            // The stop key pauses.
            166 if self.link.lock().unwrap().playing => self.toggle(),
            105 => self.seek_by(-5.0),
            106 => self.seek_by(5.0),
            103 => self.volume_by(5),
            108 => self.volume_by(-5),
            49 | 163 => self.step(1),
            25 | 165 => self.step(-1),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        let [prev, main, next] = self.controls();
        let near = |b: (i32, i32, i32)| (x - b.0).pow(2) + (y - b.1).pow(2) <= (b.2 + 4).pow(2);
        let (s, v) = (self.seek_bar(), self.volume_bar());
        if near(main) {
            self.toggle();
        } else if near(prev) {
            self.step(-1);
        } else if near(next) {
            self.step(1);
        } else if x >= s.x - 8 && x <= s.x + s.w + 8 && (y - (s.y + s.h / 2)).abs() <= 10 {
            self.dragging = Some(Drag::Seek);
            self.drag(Drag::Seek, x);
        } else if x >= v.x - 8 && x <= v.x + v.w + 8 && (y - (v.y + v.h / 2)).abs() <= 10 {
            self.dragging = Some(Drag::Volume);
            self.drag(Drag::Volume, x);
        } else if y >= LIST {
            let k = self.top + ((y - LIST) / ROW) as usize;
            if k < self.files.len() {
                self.start(k);
            }
        }
    }

    fn motion(&mut self, x: i32, _: i32) {
        if let Some(kind) = self.dragging {
            self.drag(kind, x);
        }
    }

    fn release(&mut self, _: i32, _: i32) {
        self.dragging = None;
    }

    fn scroll(&mut self, steps: i32) {
        let rows = self.rows();
        let most = self.files.len().saturating_sub(rows);
        self.top = (self.top as i32 + steps * 3).clamp(0, most as i32) as usize;
    }

    fn tick(&self) -> Option<Duration> {
        Some(Duration::from_millis(250))
    }

    fn ready(&mut self) -> bool {
        let (ended, pos, playing) = {
            let s = self.link.lock().unwrap();
            (s.ended, s.pos as u64, s.playing)
        };
        // At the end of one file comes the next, up to the end of the folder.
        if ended && self.at + 1 < self.files.len() {
            let next = self.at + 1;
            self.start(next);
            return true;
        }
        (pos, playing) != (self.shown.0, self.shown.1)
    }

    fn may_close(&mut self) -> bool {
        // The thread notices the change and lets the card go.
        self.link.lock().unwrap().file += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A short 22.05 kHz mono WAV, as a file.
    fn wav(path: &Path, seconds: f32) {
        let rate = 22050u32;
        let n = (rate as f32 * seconds) as u32;
        let mut d = Vec::new();
        d.extend(b"RIFF");
        d.extend((36 + n * 2).to_le_bytes());
        d.extend(b"WAVEfmt ");
        d.extend(16u32.to_le_bytes());
        d.extend(1u16.to_le_bytes());
        d.extend(1u16.to_le_bytes());
        d.extend(rate.to_le_bytes());
        d.extend((rate * 2).to_le_bytes());
        d.extend(2u16.to_le_bytes());
        d.extend(16u16.to_le_bytes());
        d.extend(b"data");
        d.extend((n * 2).to_le_bytes());
        for i in 0..n {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 12000.0) as i16;
            d.extend(s.to_le_bytes());
        }
        std::fs::write(path, d).unwrap();
    }

    #[test]
    fn decodes_and_resamples_a_wav() {
        let dir = std::env::temp_dir().join(format!("desk-play-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("tone.wav");
        wav(&file, 0.5);
        let samples = decode_all(&file).unwrap();
        // Half a second at 48 kHz, stereo, give or take one block.
        assert!((samples.len() as i64 - 48000).abs() < 2400, "{}", samples.len());
        assert!(samples.iter().any(|&s| s > 8000));
        assert_eq!(samples[1000], samples[1001], "mono becomes the same on both sides");
        let d = Decoding::open(&file).unwrap();
        assert!((d.len - 0.5).abs() < 0.01, "{}", d.len);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn kinds_and_times() {
        assert!(is_audio("a/B.MP3") && is_audio("x.flac") && !is_audio("x.txt"));
        assert!(is_video("film.mkv") && !is_video("song.ogg"));
        assert_eq!(time(65.4), "1:05");
        assert_eq!(time(3725.0), "1:02:05");
    }

    #[test]
    fn resampler_keeps_the_length() {
        let mut r = Resampler::new(24000);
        let input = vec![0.5f32; 2 * 2400];
        let mut total = 0;
        for chunk in input.chunks(2 * 300) {
            total += r.run(chunk).len();
        }
        assert!((total as i64 - 2 * 4800).abs() <= 4, "{}", total);
    }
}
