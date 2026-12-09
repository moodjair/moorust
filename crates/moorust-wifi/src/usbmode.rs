//! Many Realtek USB adapters first pose as a CD holding Windows drivers (0bda:1a2b).
//! Ejecting that "CD" makes the device come back as a wireless adapter.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const DRIVER_CD: (&str, &str) = ("0bda", "1a2b");

const SG_IO: libc::c_ulong = 0x2285;
const SG_DXFER_NONE: i32 = -1;

/// The kernel's sg_io_hdr, to send a SCSI command as it is.
#[repr(C)]
struct SgIo {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: *mut u8,
    cmdp: *const u8,
    sbp: *mut u8,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    usr_ptr: *mut u8,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: i32,
    duration: u32,
    info: u32,
}

fn command(fd: i32, cdb: &[u8; 6]) -> bool {
    let mut sense = [0u8; 32];
    // SAFETY: an all-zero header is valid; the pointers stay alive during the call.
    let mut io: SgIo = unsafe { std::mem::zeroed() };
    io.interface_id = 'S' as i32;
    io.dxfer_direction = SG_DXFER_NONE;
    io.cmd_len = cdb.len() as u8;
    io.cmdp = cdb.as_ptr();
    io.sbp = sense.as_mut_ptr();
    io.mx_sb_len = sense.len() as u8;
    io.timeout = 10_000;
    // SAFETY: SG_IO reads and writes the header given.
    let sent = unsafe { libc::ioctl(fd, SG_IO as _, &mut io) } == 0;
    sent && io.status == 0 && io.host_status == 0
}

fn belongs_to(block: &Path, id: (&str, &str)) -> bool {
    // Walk up from the drive to the USB device that carries it.
    let Ok(mut dir) = fs::canonicalize(block.join("device")) else {
        return false;
    };
    let read = |p: &Path| fs::read_to_string(p).unwrap_or_default().trim().to_string();
    while dir.pop() {
        if dir.join("idVendor").exists() {
            return read(&dir.join("idVendor")) == id.0 && read(&dir.join("idProduct")) == id.1;
        }
    }
    false
}

/// Eject every drive of the given USB device. Returns true if one was told to.
pub fn eject(id: (&str, &str)) -> bool {
    let Ok(blocks) = fs::read_dir("/sys/class/block") else {
        return false;
    };
    let mut found = false;
    for entry in blocks.flatten() {
        if !belongs_to(&entry.path(), id) {
            continue;
        }
        let device = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(Path::new("/dev").join(entry.file_name()));
        match device {
            Ok(d) => {
                // Allow removal, then "stop unit and eject". The device may vanish before
                // it answers, so a failed second command is not conclusive.
                command(d.as_raw_fd(), &[0x1e, 0, 0, 0, 0, 0]);
                command(d.as_raw_fd(), &[0x1b, 0, 0, 0, 0x02, 0]);
                found = true;
            }
            Err(e) => eprintln!("wifi: cannot open the driver CD: {}", e),
        }
    }
    found
}
