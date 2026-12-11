//! The app's icon, as pixel art in code.
//!
//! One 16 x 16 drawing is the source of every size of the icon: the window
//! and taskbar icon the app sets at run time, and the `.ico` file the build
//! scripts put into each program. Bigger sizes are the same drawing with
//! each pixel repeated, so the icon stays sharp at any size.

/// The app's name as Windows shows it (file properties, Task Manager).
pub const PRODUCT: &str = "p0undUI";

/// Who makes it, as shown in each program's Properties and in Windows'
/// list of installed apps.
pub const MAKER: &str = "p0undUI (open source, p0undtweaks.dev)";

/// The copyright line in each program's Properties.
pub const COPYRIGHT: &str = "Copyright (c) 2026 Li4mB. MIT licence.";

/// The sizes put into the `.ico` file, as multiples of the drawing: 16, 32,
/// 48 and 256 pixels.
pub const ICO_SCALES: [usize; 4] = [1, 2, 3, 16];

/// What each program tells Windows about itself: it runs with the rights of
/// whoever starts it (it never asks to be administrator), and it draws
/// itself sharply on every monitor, whatever that monitor's scaling.
pub const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
    </windowsSettings>
  </application>
</assembly>
"#;

/// Side of the drawing, in pixels.
pub const SIZE: usize = 16;

/// The window background of the app (red, green, blue).
pub const BACKGROUND: [u8; 3] = [0x05, 0x07, 0x05];
/// The app's green.
pub const ACCENT: [u8; 3] = [0x39, 0xFF, 0x6A];
/// The fill of a switch that is on.
pub const INSIDE: [u8; 3] = [0x0F, 0x3D, 0x1C];

/// The drawing: the app's switch, on. `.` background, `#` green, `o` the
/// dark green inside the switch.
pub const ART: [&str; SIZE] = [
    "................",
    "................",
    "................",
    "..############..",
    ".#oooooooooooo#.",
    ".#oooooooooooo#.",
    ".#oooooo#####o#.",
    ".#oooooo#####o#.",
    ".#oooooo#####o#.",
    ".#oooooo#####o#.",
    ".#oooooooooooo#.",
    ".#oooooooooooo#.",
    "..############..",
    "................",
    "................",
    "................",
];

/// The colour a character of the drawing stands for.
pub fn colour(c: char) -> [u8; 3] {
    match c {
        '#' => ACCENT,
        'o' => INSIDE,
        _ => BACKGROUND,
    }
}

/// The drawing with every pixel repeated `scale` times each way, as opaque
/// red-green-blue-alpha bytes, top row first.
pub fn rgba(scale: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(SIZE * scale * SIZE * scale * 4);
    for row in ART {
        for _ in 0..scale {
            for c in row.chars() {
                let [r, g, b] = colour(c);
                for _ in 0..scale {
                    out.extend_from_slice(&[r, g, b, 255]);
                }
            }
        }
    }
    out
}

/// One picture of an `.ico` file: an uncompressed 32-bit bitmap, bottom row
/// first, followed by an all-zero mask.
fn ico_picture(scale: usize) -> Vec<u8> {
    let side = SIZE * scale;
    let pixels = rgba(scale);
    let mask_row = side.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + pixels.len() + mask_row * side);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(side as u32).to_le_bytes());
    // The height counts the picture and its mask.
    out.extend_from_slice(&((side * 2) as u32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    // No compression; sizes and palette counts left at zero.
    out.extend_from_slice(&[0u8; 24]);
    for y in (0..side).rev() {
        for x in 0..side {
            let i = (y * side + x) * 4;
            out.extend_from_slice(&[pixels[i + 2], pixels[i + 1], pixels[i], pixels[i + 3]]);
        }
    }
    out.resize(out.len() + mask_row * side, 0);
    out
}

/// An `.ico` file holding the drawing at each of `scales` (1 is 16 pixels,
/// 16 is 256).
pub fn ico(scales: &[usize]) -> Vec<u8> {
    let pictures: Vec<Vec<u8>> = scales.iter().map(|s| ico_picture(*s)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(scales.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * scales.len();
    for (scale, picture) in scales.iter().zip(&pictures) {
        // A side of 256 is written as 0.
        let side = ((SIZE * scale) % 256) as u8;
        out.extend_from_slice(&[side, side, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(picture.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += picture.len();
    }
    for picture in pictures {
        out.extend_from_slice(&picture);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(rgba: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * width + x) * 4;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    }

    fn u16_at(b: &[u8], i: usize) -> u16 {
        u16::from_le_bytes([b[i], b[i + 1]])
    }

    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
    }

    #[test]
    fn the_drawing_is_16_by_16_in_known_colours() {
        assert_eq!(ART.len(), SIZE);
        for row in ART {
            assert_eq!(row.len(), SIZE, "{row}");
            assert!(row.chars().all(|c| matches!(c, '.' | '#' | 'o')), "{row}");
        }
    }

    #[test]
    fn the_drawing_is_the_same_left_to_right_except_for_the_thumb() {
        // The frame of the switch is symmetric; only the thumb sits to one side.
        for row in ART {
            let frame: String = row
                .chars()
                .map(|c| if c == 'o' { '#' } else { c })
                .collect();
            let no_thumb_possible = !row.contains("#####");
            if no_thumb_possible {
                let mirrored: String = frame.chars().rev().collect();
                assert_eq!(frame, mirrored, "{row}");
            }
        }
    }

    #[test]
    fn pixels_are_opaque_and_each_drawing_pixel_becomes_a_solid_block() {
        for scale in [1, 2, 3, 16] {
            let side = SIZE * scale;
            let rgba = rgba(scale);
            assert_eq!(rgba.len(), side * side * 4);
            assert!(rgba.chunks_exact(4).all(|p| p[3] == 255), "scale {scale}");
            for (y, row) in ART.iter().enumerate() {
                for (x, c) in row.chars().enumerate() {
                    let want = colour(c);
                    for (dx, dy) in [
                        (0, 0),
                        (scale - 1, 0),
                        (0, scale - 1),
                        (scale - 1, scale - 1),
                    ] {
                        let got = pixel(&rgba, side, x * scale + dx, y * scale + dy);
                        assert_eq!(
                            got,
                            [want[0], want[1], want[2], 255],
                            "({x},{y}) at scale {scale}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_corners_are_background_and_the_thumb_is_the_accent() {
        let rgba = rgba(1);
        assert_eq!(
            pixel(&rgba, SIZE, 0, 0),
            [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255]
        );
        assert_eq!(
            pixel(&rgba, SIZE, 10, 7),
            [ACCENT[0], ACCENT[1], ACCENT[2], 255]
        );
        assert_eq!(
            pixel(&rgba, SIZE, 4, 7),
            [INSIDE[0], INSIDE[1], INSIDE[2], 255]
        );
    }

    #[test]
    fn the_ico_file_lists_every_size_and_its_entries_fill_the_file_exactly() {
        let scales = [1, 2, 3, 16];
        let file = ico(&scales);
        assert_eq!(u16_at(&file, 0), 0, "reserved");
        assert_eq!(u16_at(&file, 2), 1, "type: icon");
        assert_eq!(u16_at(&file, 4) as usize, scales.len());
        let mut expected_offset = 6 + 16 * scales.len();
        for (i, scale) in scales.iter().enumerate() {
            let e = 6 + 16 * i;
            let side = SIZE * scale;
            // 256 is written as 0.
            assert_eq!(file[e] as usize, side % 256, "width of entry {i}");
            assert_eq!(file[e + 1] as usize, side % 256, "height of entry {i}");
            assert_eq!(u16_at(&file, e + 4), 1, "planes");
            assert_eq!(u16_at(&file, e + 6), 32, "bits per pixel");
            let (size, offset) = (
                u32_at(&file, e + 8) as usize,
                u32_at(&file, e + 12) as usize,
            );
            assert_eq!(offset, expected_offset, "entries are back to back");
            let mask_row = side.div_ceil(32) * 4;
            assert_eq!(size, 40 + side * side * 4 + mask_row * side);
            // The picture's own header.
            assert_eq!(u32_at(&file, offset), 40);
            assert_eq!(u32_at(&file, offset + 4) as usize, side);
            assert_eq!(
                u32_at(&file, offset + 8) as usize,
                side * 2,
                "height counts the mask too"
            );
            assert_eq!(u16_at(&file, offset + 14), 32);
            expected_offset += size;
        }
        assert_eq!(file.len(), expected_offset);
    }

    #[test]
    fn ico_pictures_are_stored_bottom_row_first_in_blue_green_red_order() {
        let file = ico(&[1]);
        let data = 6 + 16 + 40;
        // First stored pixel: bottom-left of the drawing (background).
        assert_eq!(
            &file[data..data + 4],
            &[BACKGROUND[2], BACKGROUND[1], BACKGROUND[0], 255]
        );
        // Row 7 of the drawing, column 10 (the thumb) is stored in row 16-1-7.
        let at = data + ((SIZE - 1 - 7) * SIZE + 10) * 4;
        assert_eq!(&file[at..at + 4], &[ACCENT[2], ACCENT[1], ACCENT[0], 255]);
        // The mask after the picture is all zero: every pixel is shown.
        let mask = data + SIZE * SIZE * 4;
        assert!(file[mask..].iter().all(|b| *b == 0));
    }

    #[test]
    fn the_manifest_never_asks_for_administrator_rights_and_scales_per_monitor() {
        assert!(MANIFEST.contains(r#"level="asInvoker""#));
        assert!(!MANIFEST.contains("requireAdministrator"));
        assert!(!MANIFEST.contains("highestAvailable"));
        assert!(MANIFEST.contains("PerMonitorV2"));
        // Windows 10 and 11 share this id.
        assert!(MANIFEST.contains("{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"));
        assert!(MANIFEST.trim_start().starts_with("<?xml"));
        assert_eq!(
            MANIFEST.matches("<assembly").count(),
            MANIFEST.matches("</assembly>").count()
        );
    }

    #[test]
    fn the_icon_sizes_cover_small_lists_the_taskbar_and_large_tiles() {
        let sides: Vec<usize> = ICO_SCALES.iter().map(|s| s * SIZE).collect();
        assert_eq!(sides, vec![16, 32, 48, 256]);
        assert_eq!(PRODUCT, "p0undUI");
    }

    #[test]
    fn nothing_asked_for_gives_an_empty_but_valid_file() {
        let file = ico(&[]);
        assert_eq!(file, vec![0, 0, 1, 0, 0, 0]);
        assert!(rgba(0).is_empty());
    }
}
