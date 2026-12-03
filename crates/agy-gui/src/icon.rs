use std::sync::Arc;

use eframe::egui::IconData;

pub const ICON_WIDTH: u32 = 32;
pub const ICON_HEIGHT: u32 = 32;

/// 32x32 palette-indexed bitmap for the Antigravity Monitor window icon.
/// Palette:
///   '.' = transparent
///   'B' = border (#38BDF8 / cyan-400)
///   'D' = background (#0F172A / slate-900)
///   'S' = subtle panel (#1E293B / slate-800)
///   'A' = accent bar/chevron (#38BDF8 / cyan-400)
///   'G' = healthy gauge highlight (#34D399 / emerald-400)
///   'W' = bright glyph (#F8FAFC / slate-50)
const ICON_ART: [&str; 32] = [
    "....BBBBBBBBBBBBBBBBBBBBBBBB....",
    "..BBDDDDDDDDDDDDDDDDDDDDDDDDBB..",
    ".BDDDDDDDDDDDDDDDDDDDDDDDDDDDDB.",
    ".BDDDDDDDDDDDDDDDDDDDDDDDDDDDDB.",
    "BDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDB",
    "BDDDSSSSSSSSSSSSSSSSSSSSSSSSDDDB",
    "BDDDSSSSSSSSSSSSSSSSSSSSSSSSDDDB",
    "BDDDSSSSSSSSSSWWWWSSSSSSSSSSDDDB",
    "BDDDSSSSSSSSSWWWWWWSSTSSSSSSDDDB",
    "BDDDSSSSSSSSWWWSSWWWSSSSSSSSDDDB",
    "BDDDSSSSSSSWWWSSSSWWWSSSSSSSDDDB",
    "BDDDSSSSSSWWWSSSSSSWWWSSSSSSDDDB",
    "BDDDSSSSSWWWSSSSSSSSWWWSSSSSDDDB",
    "BDDDSSSSSWWWSSSSSSSSWWWSSSSSDDDB",
    "BDDDSSSSWWWWWWWWWWWWWWWWSSSSDDDB",
    "BDDDSSSSWWWWWWWWWWWWWWWWSSSSDDDB",
    "BDDDSSSSWWWSSSSSSSSSSWWWSSSSDDDB",
    "BDDDSSSSWWWSSSSSSSSSSWWWSSSSDDDB",
    "BDDDSSSSWWWSSSSSSSSSSWWWSSSSDDDB",
    "BDDDSSSSSSSSSSSSSSSSSSSSSSSSDDDB",
    "BDDDSSSSSSSSSSSSSSSSSSSSSSSSDDDB",
    "BDDDSSGGGGGGGGGGGAAAAASSSSDDDDDB",
    "BDDDSSGGGGGGGGGGGAAAAASSSSDDDDDB",
    "BDDDSSGGGGGGGGGGGAAAAASSSSDDDDDB",
    "BDDDSSSSSSSSSSSSSSSSSSSSSSSSDDDB",
    "BDDDSSSSSSSSSSSSSSSSSSSSSSSSDDDB",
    "BDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDB",
    "BDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDB",
    ".BDDDDDDDDDDDDDDDDDDDDDDDDDDDDB.",
    ".BDDDDDDDDDDDDDDDDDDDDDDDDDDDDB.",
    "..BBDDDDDDDDDDDDDDDDDDDDDDDDBB..",
    "....BBBBBBBBBBBBBBBBBBBBBBBB....",
];

fn palette_rgba(ch: u8) -> [u8; 4] {
    match ch {
        b'B' => [0x38, 0xBD, 0xF8, 0xFF],
        b'D' => [0x0F, 0x17, 0x2A, 0xFF],
        b'S' | b'T' => [0x1E, 0x29, 0x3B, 0xFF],
        b'A' => [0x38, 0xBD, 0xF8, 0xFF],
        b'G' => [0x34, 0xD3, 0x99, 0xFF],
        b'W' => [0xF8, 0xFA, 0xFC, 0xFF],
        _ => [0x00, 0x00, 0x00, 0x00],
    }
}

/// Builds the embedded RGBA window icon for `ViewportBuilder::with_icon`.
pub fn load_app_icon() -> Arc<IconData> {
    let mut rgba = Vec::with_capacity((ICON_WIDTH * ICON_HEIGHT * 4) as usize);
    for row in ICON_ART {
        debug_assert_eq!(row.len(), ICON_WIDTH as usize);
        for &byte in row.as_bytes() {
            rgba.extend_from_slice(&palette_rgba(byte));
        }
    }
    Arc::new(IconData {
        rgba,
        width: ICON_WIDTH,
        height: ICON_HEIGHT,
    })
}

#[cfg(test)]
#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
mod tests {
    use super::*;

    #[test]
    fn icon_01_embedded_rgba_dimensions_are_valid() {
        let icon = load_app_icon();
        assert_eq!(icon.width, ICON_WIDTH);
        assert_eq!(icon.height, ICON_HEIGHT);
        assert_eq!(icon.rgba.len(), (ICON_WIDTH * ICON_HEIGHT * 4) as usize);
        // Verify icon is not completely transparent.
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|px| px[3] == 0xFF));
    }
}
