//! Writing a screenshot the compositor hands over into the user's Pictures folder.

use std::fs;
use std::io::{self, Read};
use std::process::Command;

use crate::ipc;

pub fn save(args: &[String]) -> Result<(), String> {
    let number = |i: usize| args.get(i).and_then(|a| a.parse::<u32>().ok()).filter(|n| (1..=8192).contains(n)).ok_or("usage: save-png WIDTH HEIGHT");
    let (w, h) = (number(0)?, number(1)?);
    let mut pixels = vec![0u8; w as usize * h as usize * 4];
    io::stdin().read_exact(&mut pixels).map_err(|e| e.to_string())?;
    // Stored as blue, green, red, unused.
    let rgb: Vec<u8> = pixels.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
    let folder = format!("{}/Pictures", std::env::var("HOME").unwrap_or_else(|_| "/root".into()));
    let _ = fs::create_dir_all(&folder);
    let stamp = Command::new("/bin/date").arg("+%Y%m%d-%H%M%S").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    for n in 1..100 {
        let name = if n == 1 { format!("screenshot-{}.png", stamp) } else { format!("screenshot-{}-{}.png", stamp, n) };
        match fs::OpenOptions::new().write(true).create_new(true).open(format!("{}/{}", folder, name)) {
            Ok(file) => {
                moorust_picture::encode_png(io::BufWriter::new(file), w, h, &rgb)?;
                ipc::notify(&format!("Saved Pictures/{}", name));
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                ipc::notify(&format!("screenshot: {}", e));
                return Err(e.to_string());
            }
        }
    }
    Err("too many screenshots at once".into())
}
