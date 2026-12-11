//! Display mode and scaling types (pure; the Windows calls live in
//! `p0und_win::display`).
//!
//! A [`DisplayMode`] is the journal value of
//! [`StateKey::DisplayMode`](crate::state::StateKey): the text `"WxH@Hz"`,
//! for example `"1440x1080@200"`.

use serde::{Deserialize, Serialize};

/// Largest width or height accepted (the GDI limit).
pub const MAX_DIMENSION: u32 = 16384;
/// Largest refresh rate accepted.
pub const MAX_HZ: u32 = 1000;

/// One display mode: resolution and refresh rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayMode {
    pub w: u32,
    pub h: u32,
    pub hz: u32,
}

impl DisplayMode {
    /// The mode if every field is in range (w and h in 1..=16384, hz in
    /// 1..=1000), else `None`.
    pub fn checked(w: u32, h: u32, hz: u32) -> Option<DisplayMode> {
        let dim = 1..=MAX_DIMENSION;
        (dim.contains(&w) && dim.contains(&h) && (1..=MAX_HZ).contains(&hz))
            .then_some(DisplayMode { w, h, hz })
    }

    /// `"WxH@Hz"`, e.g. `"1440x1080@200"`.
    pub fn to_text(&self) -> String {
        format!("{}x{}@{}", self.w, self.h, self.hz)
    }

    /// Strict inverse of [`DisplayMode::to_text`]: ASCII digits, one `x`,
    /// one `@`, no spaces, signs or leading `+`, every field in range.
    pub fn from_text(text: &str) -> Option<DisplayMode> {
        let (w, rest) = text.split_once('x')?;
        let (h, hz) = rest.split_once('@')?;
        DisplayMode::checked(number(w)?, number(h)?, number(hz)?)
    }
}

/// How a non-native mode is fitted to the panel (the Windows-level scaling
/// intent of the display path).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scaling {
    /// No scaling (native timing).
    Identity,
    /// Centred with black borders, no scaling.
    Centered,
    /// Stretched to fill the panel (aspect ratio not kept).
    Stretched,
    /// Scaled up keeping the aspect ratio (black bars).
    AspectCentered,
}

impl Scaling {
    pub const ALL: [Scaling; 4] = [
        Scaling::Identity,
        Scaling::Centered,
        Scaling::Stretched,
        Scaling::AspectCentered,
    ];

    /// Lowercase name: `identity`, `centered`, `stretched`, `aspectcentered`.
    pub fn to_text(&self) -> &'static str {
        match self {
            Scaling::Identity => "identity",
            Scaling::Centered => "centered",
            Scaling::Stretched => "stretched",
            Scaling::AspectCentered => "aspectcentered",
        }
    }

    /// Inverse of [`Scaling::to_text`] (exact, lowercase only).
    pub fn from_text(text: &str) -> Option<Scaling> {
        Scaling::ALL.into_iter().find(|s| s.to_text() == text)
    }
}

/// `"16:9"`, `"4:3"`, `"5:4"`, `"16:10"` or `"other"`. A ratio within 0.5 %
/// of a named one counts as it (1366x768 is "16:9").
pub fn aspect_ratio_label(m: &DisplayMode) -> &'static str {
    const NAMED: [(u32, u32, &str); 4] = [
        (16, 9, "16:9"),
        (4, 3, "4:3"),
        (5, 4, "5:4"),
        (16, 10, "16:10"),
    ];
    if m.w == 0 || m.h == 0 {
        return "other";
    }
    let ratio = f64::from(m.w) / f64::from(m.h);
    NAMED
        .iter()
        .find(|(a, b, _)| {
            let named = f64::from(*a) / f64::from(*b);
            ((ratio - named) / named).abs() <= 0.005
        })
        .map_or("other", |(_, _, label)| label)
}

/// Same resolution and a refresh rate within 1 Hz (a fractional rate such
/// as 59.94 Hz is reported as 59 or 60 depending on the API).
pub fn same_mode(a: &DisplayMode, b: &DisplayMode) -> bool {
    a.w == b.w && a.h == b.h && a.hz.abs_diff(b.hz) <= 1
}

// ------------------------------------------------------------ vibrance maps

/// Linear map of a percentage (clamped to 0..=100) onto `[min, max]`,
/// rounded to the nearest level (halves away from `min`). A degenerate or
/// reversed range (`max <= min`) gives `min`. Computed in i64, so any i32
/// range works without overflow.
///
/// The driver's neutral level is generally NOT the midpoint of its range;
/// use [`percent_to_level_with_default`] to make 50 % the neutral level.
pub fn percent_to_level(min: i32, max: i32, pct: u8) -> i32 {
    if max <= min {
        return min;
    }
    lerp(min, max, u32::from(pct.min(100)), 100)
}

/// Piecewise linear map with the driver's neutral level in the middle:
/// 0 % is `min`, 50 % is `default`, 100 % is `max`, rounded to the nearest
/// level, monotonic non-decreasing in `pct`. `pct` is clamped to 0..=100 and
/// `default` to `[min, max]`; a degenerate or reversed range gives `min`.
pub fn percent_to_level_with_default(min: i32, max: i32, default: i32, pct: u8) -> i32 {
    if max <= min {
        return min;
    }
    let default = default.clamp(min, max);
    let pct = u32::from(pct.min(100));
    if pct <= 50 {
        lerp(min, default, pct, 50)
    } else {
        lerp(default, max, pct - 50, 50)
    }
}

/// Inverse of [`percent_to_level_with_default`]: `level` (clamped to
/// `[min, max]`) as a percentage, rounded to the nearest. `default` maps to
/// 50; a degenerate or reversed range gives 50. When a half of the range has
/// fewer than 50 levels, `percent -> level -> percent` is not exact (several
/// percentages share a level), but `level -> percent -> level` is.
pub fn level_to_percent_with_default(min: i32, max: i32, default: i32, level: i32) -> u8 {
    if max <= min {
        return 50;
    }
    let default = i64::from(default.clamp(min, max));
    let level = i64::from(level.clamp(min, max));
    let (min, max) = (i64::from(min), i64::from(max));
    let pct = if level == default {
        50
    } else if level < default {
        // default > min here.
        div_round(50 * (level - min), default - min)
    } else {
        // default < max here.
        50 + div_round(50 * (level - default), max - default)
    };
    pct.clamp(0, 100) as u8
}

/// `from + round((to - from) * num / den)` for `from <= to`, `num <= den`,
/// `den > 0`, in i64 (no overflow for any i32 inputs).
fn lerp(from: i32, to: i32, num: u32, den: u32) -> i32 {
    let span = i64::from(to) - i64::from(from);
    let v = i64::from(from) + div_round(span * i64::from(num), i64::from(den));
    // Within [from, to] by construction.
    v as i32
}

/// `n / d` rounded to nearest, halves up, for `n >= 0` and `d > 0`.
fn div_round(n: i64, d: i64) -> i64 {
    (n + d / 2) / d
}

// ---------------------------------------------------------- NVIDIA scaling

/// The NVIDIA driver's display scaling (`NV_SCALING`), set per display
/// through `NvAPI_DISP_SetDisplayConfig` (`p0und_win::nvapi`).
///
/// Values copied from the public NVAPI header: `nvapi.h`, `typedef enum
/// _NV_SCALING` (<https://github.com/NVIDIA/nvapi/blob/main/nvapi.h>,
/// fetched at commit 51e5aae4bc40c3ccd3fb7d4dfd94256e7bfc496e). The header's
/// comments name what NVIDIA Control Panel shows for each ("Force GPU" is
/// "Perform scaling on: GPU"; "Balanced" lets the driver pick). Value 4 is
/// not defined by the header. The legacy header names are kept as
/// associated constants ([`NvScaling::MONITOR_SCALING`] and so on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NvScaling {
    /// `NV_SCALING_DEFAULT = 0`: "no change".
    Default,
    /// `NV_SCALING_GPU_SCALING_TO_CLOSEST = 1`: Balanced, full screen.
    GpuScalingToClosest,
    /// `NV_SCALING_GPU_SCALING_TO_NATIVE = 2`: Force GPU, full screen (the
    /// stretched-resolution setting).
    GpuScalingToNative,
    /// `NV_SCALING_GPU_SCANOUT_TO_NATIVE = 3`: Force GPU, centered / no
    /// scaling.
    GpuScanoutToNative,
    /// `NV_SCALING_GPU_SCALING_TO_ASPECT_SCANOUT_TO_NATIVE = 5`: Force GPU,
    /// aspect ratio.
    GpuScalingToAspectScanoutToNative,
    /// `NV_SCALING_GPU_SCALING_TO_ASPECT_SCANOUT_TO_CLOSEST = 6`: Balanced,
    /// aspect ratio.
    GpuScalingToAspectScanoutToClosest,
    /// `NV_SCALING_GPU_SCANOUT_TO_CLOSEST = 7`: Balanced, centered / no
    /// scaling.
    GpuScanoutToClosest,
    /// `NV_SCALING_GPU_INTEGER_ASPECT_SCALING = 8`: Force GPU, integer
    /// scaling.
    GpuIntegerAspectScaling,
    /// `NV_SCALING_CUSTOMIZED = 255`: "for future use".
    Customized,
}

impl NvScaling {
    /// Header legacy name `NV_SCALING_MONITOR_SCALING` (= 1).
    pub const MONITOR_SCALING: NvScaling = NvScaling::GpuScalingToClosest;
    /// Header legacy name `NV_SCALING_ADAPTER_SCALING` (= 2).
    pub const ADAPTER_SCALING: NvScaling = NvScaling::GpuScalingToNative;
    /// Header legacy name `NV_SCALING_CENTERED` (= 3).
    pub const CENTERED: NvScaling = NvScaling::GpuScanoutToNative;
    /// Header legacy name `NV_SCALING_ASPECT_SCALING` (= 5).
    pub const ASPECT_SCALING: NvScaling = NvScaling::GpuScalingToAspectScanoutToNative;

    pub const ALL: [NvScaling; 9] = [
        NvScaling::Default,
        NvScaling::GpuScalingToClosest,
        NvScaling::GpuScalingToNative,
        NvScaling::GpuScanoutToNative,
        NvScaling::GpuScalingToAspectScanoutToNative,
        NvScaling::GpuScalingToAspectScanoutToClosest,
        NvScaling::GpuScanoutToClosest,
        NvScaling::GpuIntegerAspectScaling,
        NvScaling::Customized,
    ];

    /// The `NV_SCALING` value.
    pub fn to_raw(self) -> u32 {
        match self {
            NvScaling::Default => 0,
            NvScaling::GpuScalingToClosest => 1,
            NvScaling::GpuScalingToNative => 2,
            NvScaling::GpuScanoutToNative => 3,
            NvScaling::GpuScalingToAspectScanoutToNative => 5,
            NvScaling::GpuScalingToAspectScanoutToClosest => 6,
            NvScaling::GpuScanoutToClosest => 7,
            NvScaling::GpuIntegerAspectScaling => 8,
            NvScaling::Customized => 255,
        }
    }

    /// The variant for an `NV_SCALING` value; `None` for values the header
    /// does not define (4, 9..=254, 256..).
    pub fn from_raw(raw: u32) -> Option<NvScaling> {
        NvScaling::ALL.into_iter().find(|s| s.to_raw() == raw)
    }

    /// Snake-case name, the same as the serde form.
    pub fn to_text(self) -> &'static str {
        match self {
            NvScaling::Default => "default",
            NvScaling::GpuScalingToClosest => "gpu_scaling_to_closest",
            NvScaling::GpuScalingToNative => "gpu_scaling_to_native",
            NvScaling::GpuScanoutToNative => "gpu_scanout_to_native",
            NvScaling::GpuScalingToAspectScanoutToNative => {
                "gpu_scaling_to_aspect_scanout_to_native"
            }
            NvScaling::GpuScalingToAspectScanoutToClosest => {
                "gpu_scaling_to_aspect_scanout_to_closest"
            }
            NvScaling::GpuScanoutToClosest => "gpu_scanout_to_closest",
            NvScaling::GpuIntegerAspectScaling => "gpu_integer_aspect_scaling",
            NvScaling::Customized => "customized",
        }
    }

    /// Inverse of [`NvScaling::to_text`] (exact, lowercase only).
    pub fn from_text(text: &str) -> Option<NvScaling> {
        NvScaling::ALL.into_iter().find(|s| s.to_text() == text)
    }
}

/// A non-empty run of ASCII digits (at most 9, so it fits a u32), else
/// `None`. No sign, no spaces.
fn number(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(w: u32, h: u32, hz: u32) -> DisplayMode {
        DisplayMode { w, h, hz }
    }

    #[test]
    fn mode_text_round_trips() {
        for mode in [
            m(1920, 1080, 200),
            m(1440, 1080, 200),
            m(1, 1, 1),
            m(16384, 16384, 1000),
            m(1280, 1024, 75),
        ] {
            let t = mode.to_text();
            assert_eq!(DisplayMode::from_text(&t), Some(mode), "{t}");
        }
        assert_eq!(m(1440, 1080, 200).to_text(), "1440x1080@200");
    }

    #[test]
    fn mode_text_rejects_anything_not_strict() {
        for bad in [
            "",
            "1920x1080",
            "1920x1080@",
            "x1080@60",
            "1920x@60",
            "1920 x1080@60",
            "1920x1080@60 ",
            " 1920x1080@60",
            "+1920x1080@60",
            "-1920x1080@60",
            "1920X1080@60",
            "1920x1080x60",
            "1920x1080@60@60",
            "1920x1080@60.0",
            "0x1080@60",
            "1920x0@60",
            "1920x1080@0",
            "16385x1080@60",
            "1920x16385@60",
            "1920x1080@1001",
            "99999999999x1080@60",
            "１920x1080@60",
            "1920x1080@6O",
            "1920x1080\0@60",
        ] {
            assert_eq!(DisplayMode::from_text(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn checked_bounds() {
        assert_eq!(
            DisplayMode::checked(1920, 1080, 200),
            Some(m(1920, 1080, 200))
        );
        assert_eq!(DisplayMode::checked(0, 1080, 60), None);
        assert_eq!(DisplayMode::checked(1920, 0, 60), None);
        assert_eq!(DisplayMode::checked(1920, 1080, 0), None);
        assert_eq!(DisplayMode::checked(16385, 1080, 60), None);
        assert_eq!(DisplayMode::checked(1920, 1080, 1001), None);
        assert!(DisplayMode::checked(16384, 16384, 1000).is_some());
    }

    #[test]
    fn mode_serde_is_plain_fields() {
        let j = serde_json::to_string(&m(1440, 1080, 200)).unwrap();
        assert_eq!(j, r#"{"w":1440,"h":1080,"hz":200}"#);
        assert_eq!(
            serde_json::from_str::<DisplayMode>(&j).unwrap(),
            m(1440, 1080, 200)
        );
    }

    #[test]
    fn scaling_text_round_trips_and_matches_serde() {
        let want = [
            (Scaling::Identity, "identity"),
            (Scaling::Centered, "centered"),
            (Scaling::Stretched, "stretched"),
            (Scaling::AspectCentered, "aspectcentered"),
        ];
        for (s, t) in want {
            assert_eq!(s.to_text(), t);
            assert_eq!(Scaling::from_text(t), Some(s));
            assert_eq!(serde_json::to_string(&s).unwrap(), format!("\"{t}\""));
        }
        assert_eq!(Scaling::ALL.len(), 4);
        for bad in [
            "",
            "Identity",
            "STRETCHED",
            " stretched",
            "aspect",
            "custom",
            "4",
        ] {
            assert_eq!(Scaling::from_text(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn aspect_labels() {
        for (w, h, want) in [
            (1920, 1080, "16:9"),
            (2560, 1440, "16:9"),
            (1280, 720, "16:9"),
            (1366, 768, "16:9"),
            (1360, 768, "16:9"),
            (1440, 1080, "4:3"),
            (1024, 768, "4:3"),
            (800, 600, "4:3"),
            (1280, 960, "4:3"),
            (1280, 1024, "5:4"),
            (1680, 1050, "16:10"),
            (1920, 1200, "16:10"),
            (1600, 1024, "other"),
            (2560, 1080, "other"),
            (1080, 1920, "other"),
            (1, 1, "other"),
        ] {
            assert_eq!(aspect_ratio_label(&m(w, h, 60)), want, "{w}x{h}");
        }
    }

    #[test]
    fn percent_to_level_is_a_clamped_rounded_linear_map() {
        for (min, max, pct, want) in [
            (0, 100, 0, 0),
            (0, 100, 100, 100),
            (0, 100, 50, 50),
            (0, 100, 101, 100),
            (0, 100, 255, 100),
            (0, 63, 50, 32), // 31.5 rounds up
            (0, 63, 1, 1),   // 0.63 rounds to 1
            (0, 63, 99, 62), // 62.37
            (-50, 50, 0, -50),
            (-50, 50, 50, 0),
            (-50, 50, 100, 50),
            (-63, 63, 25, -31), // -31.5 rounds towards max
            (5, 5, 0, 5),
            (5, 5, 100, 5),
            (10, 0, 100, 10), // reversed range: min
            (i32::MIN, i32::MAX, 0, i32::MIN),
            (i32::MIN, i32::MAX, 100, i32::MAX),
            (i32::MIN, i32::MAX, 50, 0),
            (i32::MAX - 1, i32::MAX, 100, i32::MAX),
        ] {
            assert_eq!(
                percent_to_level(min, max, pct),
                want,
                "({min}, {max}, {pct})"
            );
        }
    }

    #[test]
    fn percent_to_level_with_default_puts_the_default_at_fifty() {
        for (min, max, def, pct, want) in [
            (0, 63, 0, 0, 0),
            (0, 63, 0, 50, 0),
            (0, 63, 0, 100, 63),
            (0, 63, 0, 75, 32), // 31.5 rounds up
            (0, 63, 0, 51, 1),  // 1.26
            (-50, 50, 0, 25, -25),
            (-50, 50, 0, 50, 0),
            (-50, 50, 0, 100, 50),
            (-50, 50, 0, 0, -50),
            (0, 100, 100, 50, 100), // default == max
            (0, 100, 100, 25, 50),
            (0, 100, 100, 100, 100),
            (0, 100, 0, 49, 0), // default == min
            (0, 100, 0, 51, 2),
            (0, 100, 500, 50, 100), // default clamped to max
            (0, 100, -7, 50, 0),    // default clamped to min
            (0, 100, 30, 200, 100), // pct clamped
            (7, 7, 7, 80, 7),       // min == max
            (9, 3, 5, 80, 9),       // reversed range: min
            (i32::MIN, i32::MAX, 0, 0, i32::MIN),
            (i32::MIN, i32::MAX, 0, 50, 0),
            (i32::MIN, i32::MAX, 0, 100, i32::MAX),
            (i32::MIN, i32::MAX, i32::MAX, 50, i32::MAX),
            (i32::MIN, i32::MAX, i32::MIN, 100, i32::MAX),
        ] {
            assert_eq!(
                percent_to_level_with_default(min, max, def, pct),
                want,
                "({min}, {max}, {def}, {pct})"
            );
        }
    }

    const RANGES: [(i32, i32, i32); 12] = [
        (0, 63, 0),
        (0, 100, 50),
        (-50, 50, 0),
        (-10, 10, 0),
        (0, 100, 0),
        (0, 100, 100),
        (0, 1000, 500),
        (-100, 7, -3),
        (3, 3, 3),
        (1, 2, 1),
        (i32::MIN, i32::MAX, 0),
        (i32::MIN, i32::MAX, i32::MIN),
    ];

    #[test]
    fn with_default_is_monotonic_and_hits_the_ends() {
        for (min, max, def) in RANGES {
            let mut prev = i32::MIN;
            for pct in 0..=255u8 {
                let l = percent_to_level_with_default(min, max, def, pct);
                assert!(l >= prev, "({min}, {max}, {def}) {pct}: {l} < {prev}");
                assert!((min..=max).contains(&l), "({min}, {max}, {def}) {pct}");
                prev = l;
            }
            assert_eq!(percent_to_level_with_default(min, max, def, 0), min);
            assert_eq!(percent_to_level_with_default(min, max, def, 50), def);
            assert_eq!(percent_to_level_with_default(min, max, def, 100), max);
            // The plain map is monotonic too.
            let mut prev = i32::MIN;
            for pct in 0..=255u8 {
                let l = percent_to_level(min, max, pct);
                assert!(l >= prev && (min..=max).contains(&l), "{pct}");
                prev = l;
            }
        }
    }

    #[test]
    fn level_to_percent_with_default_table() {
        for (min, max, def, level, want) in [
            (0, 63, 0, 0, 50),
            (0, 63, 0, 63, 100),
            (0, 63, 0, 32, 75), // 25.4 + 50
            (0, 63, 0, -5, 50), // clamped to min == default
            (0, 63, 0, 99, 100),
            (-50, 50, 0, -50, 0),
            (-50, 50, 0, -25, 25),
            (-50, 50, 0, 50, 100),
            (0, 100, 100, 100, 50),
            (0, 100, 100, 0, 0),
            (4, 4, 4, 4, 50),
            (9, 3, 5, 5, 50),
            (i32::MIN, i32::MAX, 0, i32::MIN, 0),
            (i32::MIN, i32::MAX, 0, i32::MAX, 100),
            (i32::MIN, i32::MAX, 0, 0, 50),
        ] {
            assert_eq!(
                level_to_percent_with_default(min, max, def, level),
                want,
                "({min}, {max}, {def}, {level})"
            );
        }
    }

    #[test]
    fn round_trips() {
        // Every level survives level -> percent -> level when each half of
        // the range has at most 50 levels.
        for (min, max, def) in [
            (0, 63, 32),
            (-50, 50, 0),
            (-10, 10, 0),
            (0, 100, 50),
            (1, 2, 1),
        ] {
            for level in min..=max {
                let p = level_to_percent_with_default(min, max, def, level);
                assert_eq!(
                    percent_to_level_with_default(min, max, def, p),
                    level,
                    "({min}, {max}, {def}) level {level} -> {p}%"
                );
            }
        }
        // Every percent survives percent -> level -> percent when each half
        // has at least 50 levels.
        for (min, max, def) in [(0, 100, 50), (-50, 50, 0), (0, 1000, 500), (-100, 900, 0)] {
            for pct in 0..=100u8 {
                let l = percent_to_level_with_default(min, max, def, pct);
                assert_eq!(
                    level_to_percent_with_default(min, max, def, l),
                    pct,
                    "({min}, {max}, {def}) {pct}% -> {l}"
                );
            }
        }
    }

    #[test]
    fn nv_scaling_raw_values_are_pinned_to_the_header() {
        // nvapi.h, typedef enum _NV_SCALING.
        let want = [
            (NvScaling::Default, 0, "default"),
            (NvScaling::GpuScalingToClosest, 1, "gpu_scaling_to_closest"),
            (NvScaling::GpuScalingToNative, 2, "gpu_scaling_to_native"),
            (NvScaling::GpuScanoutToNative, 3, "gpu_scanout_to_native"),
            (
                NvScaling::GpuScalingToAspectScanoutToNative,
                5,
                "gpu_scaling_to_aspect_scanout_to_native",
            ),
            (
                NvScaling::GpuScalingToAspectScanoutToClosest,
                6,
                "gpu_scaling_to_aspect_scanout_to_closest",
            ),
            (NvScaling::GpuScanoutToClosest, 7, "gpu_scanout_to_closest"),
            (
                NvScaling::GpuIntegerAspectScaling,
                8,
                "gpu_integer_aspect_scaling",
            ),
            (NvScaling::Customized, 255, "customized"),
        ];
        assert_eq!(NvScaling::ALL.len(), want.len());
        for (s, raw, text) in want {
            assert_eq!(s.to_raw(), raw, "{s:?}");
            assert_eq!(NvScaling::from_raw(raw), Some(s));
            assert_eq!(s.to_text(), text);
            assert_eq!(NvScaling::from_text(text), Some(s));
            assert_eq!(serde_json::to_string(&s).unwrap(), format!("\"{text}\""));
        }
        for raw in [4, 9, 100, 254, 256, u32::MAX] {
            assert_eq!(NvScaling::from_raw(raw), None, "{raw}");
        }
        for bad in [
            "",
            "Default",
            "gpu",
            "2",
            " default",
            "GPU_SCALING_TO_NATIVE",
        ] {
            assert_eq!(NvScaling::from_text(bad), None, "{bad:?}");
        }
        assert_eq!(NvScaling::MONITOR_SCALING.to_raw(), 1);
        assert_eq!(NvScaling::ADAPTER_SCALING.to_raw(), 2);
        assert_eq!(NvScaling::CENTERED.to_raw(), 3);
        assert_eq!(NvScaling::ASPECT_SCALING.to_raw(), 5);
    }

    #[test]
    fn same_mode_tolerates_one_hz() {
        assert!(same_mode(&m(1920, 1080, 60), &m(1920, 1080, 60)));
        assert!(same_mode(&m(1920, 1080, 59), &m(1920, 1080, 60)));
        assert!(same_mode(&m(1920, 1080, 60), &m(1920, 1080, 59)));
        assert!(!same_mode(&m(1920, 1080, 58), &m(1920, 1080, 60)));
        assert!(!same_mode(&m(1920, 1080, 200), &m(1920, 1080, 144)));
        assert!(!same_mode(&m(1440, 1080, 200), &m(1920, 1080, 200)));
        assert!(!same_mode(&m(1920, 1050, 200), &m(1920, 1080, 200)));
    }
}
