//! The screen, through kernel mode setting with a "dumb" buffer (no GPU needed).

use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, BorrowedFd};

use drm::buffer::{Buffer, DrmFourcc};
use drm::control::{connector, crtc, dumbbuffer::DumbBuffer, framebuffer, ClipRect, Device as ControlDevice};
use drm::Device;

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
    pub width: i32,
    pub height: i32,
    _crtc: crtc::Handle,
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
        Ok(Output { card, buffer, fb, width: w as i32, height: h as i32, _crtc: crtc })
    }

    /// Put a finished frame (width x height pixels) on the screen.
    pub fn present(&mut self, frame: &[u32]) {
        let pitch = self.buffer.pitch() as usize;
        let (w, h) = (self.width as usize, self.height as usize);
        if let Ok(mut map) = self.card.map_dumb_buffer(&mut self.buffer) {
            for y in 0..h {
                let row = &mut map.as_mut()[y * pitch..y * pitch + w * 4];
                for (out, p) in row.chunks_exact_mut(4).zip(&frame[y * w..(y + 1) * w]) {
                    out.copy_from_slice(&p.to_le_bytes());
                }
            }
        }
        // Virtual screens only repaint what they are told has changed.
        let _ = self.card.dirty_framebuffer(self.fb, &[ClipRect::new(0, 0, w as u16, h as u16)]);
    }
}
