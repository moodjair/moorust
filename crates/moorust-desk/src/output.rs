//! The screen, through kernel mode setting with a "dumb" buffer (no GPU needed).

use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd};

use drm::buffer::{Buffer, DrmFourcc};
use drm::control::{self, connector, crtc, dumbbuffer::DumbBuffer, framebuffer, ClipRect, Device as ControlDevice};
use drm::Device;

use crate::light::Warm;

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl Device for Card {}
impl ControlDevice for Card {}

pub struct Output {
    card: Card,
    buffer: DumbBuffer,
    fb: framebuffer::Handle,
    /// The size the desktop is drawn at: the mode divided by the scale.
    pub width: i32,
    pub height: i32,
    scale: i32,
    crtc: crtc::Handle,
    connector: connector::Handle,
    modes: Vec<control::Mode>,
}

impl Output {
    pub fn open() -> Result<Output, String> {
        let mut last = "no /dev/dri/card*: no graphics driver".to_string();
        for n in 0..4 {
            let path = format!("/dev/dri/card{}", n);
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
            match Self::set_up(Card(file)) {
                Ok(o) => return Ok(o),
                Err(e) => last = format!("{}: {}", path, e),
            }
        }
        Err(last)
    }

    fn set_up(card: Card) -> Result<Output, String> {
        let err = |e: std::io::Error| e.to_string();
        let res = card.resource_handles().map_err(err)?;
        let con: connector::Info = res
            .connectors()
            .iter()
            .filter_map(|&c| card.get_connector(c, true).ok())
            .find(|c| c.state() == connector::State::Connected && !c.modes().is_empty())
            .ok_or("no connected screen")?;
        // The first mode is the one the screen prefers.
        let mode = con.modes()[0];
        let (w, h) = mode.size();
        let crtc = con
            .encoders()
            .iter()
            .filter_map(|&e| card.get_encoder(e).ok())
            .find_map(|e| e.crtc().or_else(|| res.filter_crtcs(e.possible_crtcs()).first().copied()))
            .ok_or("no display controller for the screen")?;
        let buffer = card.create_dumb_buffer((w as u32, h as u32), DrmFourcc::Xrgb8888, 32).map_err(err)?;
        let fb = card.add_framebuffer(&buffer, 24, 32).map_err(err)?;
        card.set_crtc(crtc, Some(fb), (0, 0), &[con.handle()], Some(mode)).map_err(err)?;
        Ok(Output { card, buffer, fb, width: w as i32, height: h as i32, scale: 1, crtc, connector: con.handle(), modes: con.modes().to_vec() })
    }

    /// The sizes the screen offers, the preferred one first.
    pub fn sizes(&self) -> Vec<String> {
        let mut all: Vec<String> = self.modes.iter().map(|m| format!("{}x{}", m.size().0, m.size().1)).collect();
        let mut seen = std::collections::HashSet::new();
        all.retain(|s| seen.insert(s.clone()));
        all
    }

    /// Switch to the mode of that size (else the preferred one) and draw `scale` times as
    /// large. True if anything changed.
    pub fn configure(&mut self, size: &str, scale: i32) -> bool {
        let mode = self.modes.iter().find(|m| format!("{}x{}", m.size().0, m.size().1) == size).or(self.modes.first()).copied();
        let Some(mode) = mode else { return false };
        let (w, h) = mode.size();
        // Doubling needs room for the windows and the panel.
        let scale = if scale == 2 && w >= 1600 { 2 } else { 1 };
        let logical = (w as i32 / scale, h as i32 / scale);
        if (self.width, self.height, self.scale) == (logical.0, logical.1, scale) {
            return false;
        }
        let Ok(buffer) = self.card.create_dumb_buffer((w as u32, h as u32), DrmFourcc::Xrgb8888, 32) else { return false };
        let Ok(fb) = self.card.add_framebuffer(&buffer, 24, 32) else { return false };
        if self.card.set_crtc(self.crtc, Some(fb), (0, 0), &[self.connector], Some(mode)).is_err() {
            let _ = self.card.destroy_framebuffer(fb);
            let _ = self.card.destroy_dumb_buffer(buffer);
            return false;
        }
        let _ = self.card.destroy_framebuffer(std::mem::replace(&mut self.fb, fb));
        let _ = self.card.destroy_dumb_buffer(std::mem::replace(&mut self.buffer, buffer));
        (self.width, self.height, self.scale) = (logical.0, logical.1, scale);
        true
    }

    /// Put a finished frame (width x height pixels) on the screen, through the night light's
    /// filter when it is on. The filter is applied here, in the one copy every frame makes
    /// anyway, so it costs a multiplication per pixel and nothing per window.
    pub fn present(&mut self, frame: &[u32], warm: Option<Warm>) {
        let pitch = self.buffer.pitch() as usize;
        let (w, h, scale) = (self.width as usize, self.height as usize, self.scale as usize);
        let mut warmed: Vec<u32> = Vec::new();
        if let Ok(mut map) = self.card.map_dumb_buffer(&mut self.buffer) {
            for y in 0..h * scale {
                let row = &mut map.as_mut()[y * pitch..y * pitch + w * scale * 4];
                let source = &frame[y / scale * w..(y / scale + 1) * w];
                let from: &[u32] = match warm {
                    Some(warm) => {
                        // A doubled screen shows each row twice: filter it once.
                        if y % scale == 0 {
                            warmed.clear();
                            warmed.extend(source.iter().map(|&p| warm.apply(p)));
                        }
                        &warmed
                    }
                    None => source,
                };
                for (i, out) in row.chunks_exact_mut(4).enumerate() {
                    out.copy_from_slice(&from[i / scale].to_le_bytes());
                }
            }
        }
        // Virtual screens only repaint what they are told has changed.
        let _ = self.card.dirty_framebuffer(self.fb, &[ClipRect::new(0, 0, (w * scale) as u16, (h * scale) as u16)]);
    }
}
