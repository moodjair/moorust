//! What a device says about itself while we search: the "extended inquiry response" of
//! classic Bluetooth and the advertising data of LE share one format, a list of
//! (length, type, data) records.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Eir {
    pub name: Option<String>,
    /// Class of device (classic Bluetooth), 24 bits.
    pub class: Option<u32>,
    /// GAP appearance (LE), 16 bits.
    pub appearance: Option<u16>,
    pub uuid16: Vec<u16>,
}

pub const UUID_HID_CLASSIC: u16 = 0x1124;
/// The A2DP sink service: headphones and speakers.
const UUID_AUDIO_SINK: u16 = 0x110B;
pub const UUID_HID_LE: u16 = 0x1812;

pub fn parse(mut data: &[u8]) -> Eir {
    let mut eir = Eir::default();
    let mut short_name = None;
    while let Some((&len, rest)) = data.split_first() {
        let len = len as usize;
        // A zero length ends the significant part; the rest is padding.
        if len == 0 || len > rest.len() {
            break;
        }
        let (kind, value) = (rest[0], &rest[1..len]);
        match kind {
            0x02 | 0x03 => eir.uuid16.extend(value.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]]))),
            0x08 => short_name = Some(clean(value)),
            0x09 => eir.name = Some(clean(value)),
            0x0D if value.len() >= 3 => eir.class = Some(u32::from_le_bytes([value[0], value[1], value[2], 0])),
            0x19 if value.len() >= 2 => eir.appearance = Some(u16::from_le_bytes([value[0], value[1]])),
            _ => {}
        }
        data = &rest[len..];
    }
    if eir.name.is_none() {
        eir.name = short_name;
    }
    eir
}

/// A name as text for one line: no control characters, which also keeps it safe in the
/// line-based files we write.
pub fn clean(raw: &[u8]) -> String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string()
}

/// What sort of device: from the class of device (classic), the appearance (LE) or the
/// services it lists.
pub fn kind(class: Option<u32>, appearance: Option<u16>, uuids: &[u16]) -> &'static str {
    if let Some(c) = class {
        let major = (c >> 8) & 0x1f;
        let minor = (c >> 2) & 0x3f;
        match major {
            0x05 => {
                return match (minor & 0x0f, minor >> 4) {
                    (1, _) => "joystick",
                    (2, _) => "gamepad",
                    (_, 1) | (_, 3) => "keyboard",
                    (_, 2) => "mouse",
                    _ => "input",
                }
            }
            0x01 => return "computer",
            0x02 => return "phone",
            0x04 => return "audio",
            _ => {}
        }
    }
    if let Some(a) = appearance {
        match (a >> 6, a & 0x3f) {
            (0x0f, 1) => return "keyboard",
            (0x0f, 2) => return "mouse",
            (0x0f, 3) => return "joystick",
            (0x0f, 4) => return "gamepad",
            (0x0f, _) => return "input",
            (0x01, _) => return "phone",
            (0x02, _) => return "computer",
            _ => {}
        }
    }
    if uuids.iter().any(|&u| u == UUID_HID_LE || u == UUID_HID_CLASSIC) {
        return "input";
    }
    if uuids.contains(&UUID_AUDIO_SINK) {
        return "audio";
    }
    "other"
}

/// Kinds we know how to connect as an input device.
pub fn is_input(kind: &str) -> bool {
    matches!(kind, "keyboard" | "mouse" | "gamepad" | "joystick" | "input")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_keyboard() {
        // Complete name "K380", class 0x002540 (peripheral, keyboard), HID UUID.
        let data = [5, 0x09, b'K', b'3', b'8', b'0', 4, 0x0D, 0x40, 0x25, 0x00, 3, 0x03, 0x24, 0x11, 0, 0, 0];
        let e = parse(&data);
        assert_eq!(e.name.as_deref(), Some("K380"));
        assert_eq!(e.class, Some(0x002540));
        assert_eq!(e.uuid16, vec![0x1124]);
        assert_eq!(kind(e.class, e.appearance, &e.uuid16), "keyboard");
    }

    #[test]
    fn le_mouse() {
        // Flags, appearance 0x03C2 (mouse), short name only, HID service.
        let data = [2, 0x01, 0x06, 3, 0x19, 0xC2, 0x03, 3, 0x08, b'M', b'X', 3, 0x02, 0x12, 0x18];
        let e = parse(&data);
        assert_eq!(e.name.as_deref(), Some("MX"));
        assert_eq!(e.appearance, Some(0x03C2));
        assert_eq!(kind(e.class, e.appearance, &e.uuid16), "mouse");
    }

    #[test]
    fn kinds() {
        // Gamepad: peripheral with minor bits 0b000010 (gamepad).
        assert_eq!(kind(Some(0x000508), None, &[]), "gamepad");
        assert_eq!(kind(Some(0x002580), None, &[]), "mouse");
        assert_eq!(kind(Some(0x5a020c), None, &[]), "phone");
        assert_eq!(kind(None, Some(0x03C4), &[]), "gamepad");
        assert_eq!(kind(None, None, &[0x1812]), "input");
        assert_eq!(kind(None, None, &[]), "other");
        // Headphones: class 0x240404, or only the A2DP sink service.
        assert_eq!(kind(Some(0x240404), None, &[]), "audio");
        assert_eq!(kind(None, None, &[0x110B]), "audio");
        assert!(is_input("gamepad") && !is_input("phone"));
    }

    #[test]
    fn broken_records() {
        // A record running past the end is ignored, and so is everything after it.
        assert_eq!(parse(&[9, 0x09, b'a']), Eir::default());
        assert_eq!(parse(&[]), Eir::default());
        // Control characters do not reach our files.
        assert_eq!(parse(&[4, 0x09, b'a', b'\n', b'b']).name.as_deref(), Some("a b"));
    }
}
