//! An implementation of IR-based dust removal following @a6o's [openICE](https://github.com/a6o/openICE)
//!
//! Some design notes: gotta go fast at all costs.
//! I don't care about matchin Nikon bit-for-bit. It need to look correct and not waste my time.

use crate::scan::profile::Film;
use fearless_simd::{Level, Select, Simd, SimdBase, dispatch};
use rayon::prelude::*;
use std::sync::{LazyLock, Mutex};
use tracing::warn;

// -----  constants

/// The R->IR leakage ICE uses for a positive when no clear tile measures one (ICEDLL.dll 3.0.0.4012, 0x109cc0a8)
const POSITIVE_LEAKAGE: f32 = 0.14;

/// The R->IR leakage ICE uses for a negative when no clear tile measures one (ICEDLL.dll 3.0.0.4012, 0x109cc0a4)
const NEGATIVE_LEAKAGE: f32 = 0.17;

/// The maximum value of a 16-bit sample
const M: f32 = 65535.0;

/// The raw IR value above which film counts as "clear"
const TAU: f32 = 8847.23;

/// Only consider dye leakage between these values (+/-). Another strange Nikon constant.
const SLOPE_LIMIT: f32 = 0.2;

/// Weight floor
const W_FLOOR: f32 = 0.02;

/// Clean-film margin anchor: `b = D(floor(0.98M)) - M`
const B_ANCHOR: f32 = 0.98;

/// Dust floor anchor: `phi = D(floor(0.065M))`
const PHI_ANCHOR: f32 = 0.065;

/// What resolution we switch to the weird nikon horizontally-adjecent pixel thing
const MIN3_DPI: u32 = 550;

/// Detail-band gain, indexed by [`Quality`]
const DETAIL_GAIN: [f32; 2] = [1.25, 1.0];

/// Dither amplitude per channel
const ALPHA: [f32; 3] = [0.015, 0.015, 0.025];

/// How many samples one rayon task takes on a whole-plane pass
const CHUNK: usize = 1 << 16;

/// Which scanner's constants to run. ICE calls these profiles "kinds"
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Model {
    /// Kind 7
    #[default]
    Ls9000,
    /// Kind 8
    Ls5000,
    /// Kind 9
    Ls50,
}

/// Every unit we know of onto the three kinds ICE ships.
///
/// Not the same grouping as [`crate::scan::profile`]'s `Family`, which pairs
/// the LS-50 with the LS-5000 because their color measurements are identical.
/// ICE gives the LS-50 its own coefficient table, so here they are apart.
///
/// Only the LS-9000, LS-5000 and LS-50 are in pipeline.md. The other three
/// are put with the sibling they share a generation and a sensor format with,
/// which is a guess, not something the document says
impl From<crate::protocol::model::Model> for Model {
    fn from(model: crate::protocol::model::Model) -> Self {
        use crate::protocol::model::Model as Unit;
        match model {
            Unit::Ls9000 | Unit::Ls8000 => Self::Ls9000,
            Unit::Ls5000 | Unit::Ls4000 => Self::Ls5000,
            Unit::Ls50 | Unit::Ls40 => Self::Ls50,
        }
    }
}

/// Nikon Scan's two ICE settings
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// Detail boosted 1.25x, and no pixel comes out darker than it scanned
    #[default]
    Normal,
    /// Detail at unity with both clamps off, so every pixel is rewritten
    Fine,
}

/// The constants that differ between scanners
struct Profile {
    /// Gate bias
    theta: f32,
    /// IR-reference gain per channel
    gamma: [f32; 3],
    /// Dither band edges, as fractions of full scale
    dither: [f32; 2],
    /// At or below this resolution beta collapses to the center
    contrast_dpi: u32,
    /// Weight-ramp anchor, `D(floor(0.85M)) - M`
    ramp: f32,
    /// Soft-threshold coefficients, `[channel][band] = (a_hi, a_lo)`
    a: [[(f32, f32); 3]; 3],
}

/// Indexed by [`Model`]
const PROFILES: [Profile; 3] = [
    // Kind 7, LS-9000
    Profile {
        theta: 0.0,
        gamma: [1.100; 3],
        dither: [0.04, 0.96],
        contrast_dpi: 950,
        ramp: -960.42,
        a: [
            [(1.360, 1.320), (1.370, 1.300), (1.340, 1.250)],
            [(1.370, 1.300), (1.350, 1.290), (1.300, 1.240)],
            [(1.340, 1.250), (1.320, 1.250), (1.250, 1.210)],
        ],
    },
    // Kind 8, LS-5000
    Profile {
        theta: 1.0,
        gamma: [1.100; 3],
        dither: [0.01, 0.99],
        contrast_dpi: 1600,
        ramp: -960.42,
        a: [
            [(1.210, 1.090), (1.170, 1.080), (1.040, 0.960)],
            [(1.230, 1.130), (1.140, 1.050), (0.930, 0.840)],
            [(1.130, 1.040), (1.080, 1.020), (0.970, 0.890)],
        ],
    },
    // Kind 9, LS-50
    Profile {
        theta: 1.0,
        gamma: [1.000; 3],
        dither: [0.01, 0.99],
        contrast_dpi: 2500,
        ramp: -960.52,
        a: [
            [(2.210, 2.090), (2.170, 2.080), (2.040, 1.960)],
            [(2.230, 2.130), (2.140, 2.050), (1.930, 1.840)],
            [(2.130, 2.040), (2.080, 2.020), (1.970, 1.890)],
        ],
    },
];

/// Row spans `(dy, dx_lo, dx_hi)` of the 9x9 octagonal box: `max(|dx|,|dy|) <= 4` and `|dx| + |dy| <= 6`
const LEVEL0: [(i32, i32, i32); 9] = [
    (-4, -2, 2),
    (-3, -3, 3),
    (-2, -4, 4),
    (-1, -4, 4),
    (0, -4, 4),
    (1, -4, 4),
    (2, -4, 4),
    (3, -3, 3),
    (4, -2, 2),
];

/// The 5x5 octagon: `max(|dx|,|dy|) <= 2` and `|dx| + |dy| <= 3`
const LEVEL1: [(i32, i32, i32); 5] = [(-2, -1, 1), (-1, -2, 2), (0, -2, 2), (1, -2, 2), (2, -1, 1)];

/// The 3x3 binomial tent, weighted `T[dy] * T[dx] / 16`
const TENT: [f32; 3] = [1.0, 2.0, 1.0];

// ----- options

/// What to run the pipeline as
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// model options
    pub model: Model,
    /// quality options
    pub quality: Quality,
    /// scan resolution
    pub dpi: u32,
}

/// Every constant of the pipeline. [`Settings::new`] gives the ones ICE uses
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass,
    pyo3::pyclass(name = "DustSettings", get_all, set_all, eq, module = "nkscan")
)]
pub struct Settings {
    /// The raw infrared sample above which film is clear. Calibration reads clear film only
    pub clear_level: f32,
    /// The largest red to infrared leakage slope that calibration accepts, either sign
    pub leakage_limit: f32,
    /// The red to infrared leakage where calibration measures none
    pub default_leakage: f32,
    /// Gate bias, in density. A larger value rebuilds more pixels
    pub bias: f32,
    /// The lowest weight of a dusty pixel
    pub weight_floor: f32,
    /// Where the weight starts to fall below clear film, as a fraction of full scale
    pub margin: f32,
    /// How far below that the weight gets to zero, in density. Always negative
    pub ramp: f32,
    /// The infrared level that is too dark to rebuild, as a fraction of full scale
    pub dark_level: f32,
    /// How much of the lost infrared goes back into red, green and blue
    pub gain: [f32; 3],
    /// Detail-band gain
    pub detail_gain: f32,
    /// Soft-threshold coefficients, `[channel][band] = (high, low)`
    pub thresholds: [[(f32, f32); 3]; 3],
    /// Dither amplitude of red, green and blue
    pub dither: [f32; 3],
    /// The levels between which dither applies, as fractions of full scale
    pub dither_range: [f32; 2],
    /// Keep a rebuilt pixel from coming out darker than it scanned
    pub lighten_only: bool,
    /// Weigh a pixel by the darkest of itself and its left and right neighbors
    pub widen: bool,
    /// Measure the infrared contrast over a pixel and its four neighbors
    pub cross_contrast: bool,
}

impl Settings {
    /// The constants ICE uses for `opts` and `film`
    pub fn new(opts: &Options, film: Film) -> Self {
        let profile = &PROFILES[opts.model as usize];
        Self {
            clear_level: TAU,
            leakage_limit: SLOPE_LIMIT,
            default_leakage: match film {
                Film::Negative | Film::MonochromeNegative => NEGATIVE_LEAKAGE,
                Film::Positive | Film::Kodachrome => POSITIVE_LEAKAGE,
            },
            bias: profile.theta,
            weight_floor: W_FLOOR,
            margin: B_ANCHOR,
            ramp: profile.ramp,
            dark_level: PHI_ANCHOR,
            gain: profile.gamma,
            detail_gain: DETAIL_GAIN[opts.quality as usize],
            thresholds: profile.a,
            dither: ALPHA,
            dither_range: profile.dither,
            lighten_only: matches!(opts.quality, Quality::Normal),
            widen: opts.dpi > MIN3_DPI,
            cross_contrast: opts.dpi > profile.contrast_dpi,
        }
    }

    /// Refuse values that the pipeline has no meaning for, with the name of the setting
    pub fn check(&self) -> Result<(), &'static str> {
        let fraction = |v: f32| (0.0..=1.0).contains(&v);
        let positive = |v: f32| v.is_finite() && v >= 0.0;
        let [lo, hi] = self.dither_range;
        let rules = [
            (
                (0.0..M).contains(&self.clear_level),
                "clear_level must be from 0 to below 65535",
            ),
            (
                fraction(self.leakage_limit) && self.leakage_limit < 1.0,
                "leakage_limit must be from 0 to below 1",
            ),
            (
                self.default_leakage.abs() < 1.0,
                "default_leakage must be between -1 and 1",
            ),
            (self.bias.is_finite(), "bias must be finite"),
            (
                fraction(self.weight_floor) && self.weight_floor > 0.0,
                "weight_floor must be above 0 and at most 1",
            ),
            (fraction(self.margin), "margin must be from 0 to 1"),
            (
                self.ramp.is_finite() && self.ramp < 0.0,
                "ramp must be below 0",
            ),
            (fraction(self.dark_level), "dark_level must be from 0 to 1"),
            (
                self.gain.into_iter().all(positive),
                "gain must be 0 or more",
            ),
            (positive(self.detail_gain), "detail_gain must be 0 or more"),
            (
                // The dead zone in `rebuild_at` adds its two sides, which is exact only in this order
                self.thresholds
                    .iter()
                    .flatten()
                    .all(|&(high, low)| high.is_finite() && low > 0.0 && high >= low),
                "each threshold must be (high, low) with high >= low > 0",
            ),
            (
                self.dither.into_iter().all(positive),
                "dither must be 0 or more",
            ),
            (
                fraction(lo) && fraction(hi) && lo < hi,
                "dither_range must be (low, high) from 0 to 1",
            ),
        ];
        rules
            .into_iter()
            .find(|(ok, _)| !ok)
            .map_or(Ok(()), |(_, rule)| Err(rule))
    }
}

/// All the parameters needed to complete the pass
#[derive(Debug, Clone)]
struct Params {
    /// R->IR leakage slope
    c: f32,
    /// Clear-film IR density with the leakage taken out
    ir_ref: f32,
    /// Gate bias
    theta: f32,
    /// `IR_ref + b`
    ramp_bias: f32,
    /// `s`, the ramp's reciprocal slope
    ramp_s: f32,
    /// Weight floor
    w_floor: f32,
    /// Dust floor
    phi: f32,
    /// Dither band edges, in density
    eta: [f32; 2],
    /// Dither amplitude per channel
    alpha: [f32; 3],
    /// IR-reference gain per channel
    gamma: [f32; 3],
    /// Soft-threshold coefficients
    a: [[(f32, f32); 3]; 3],
    /// Detail-band gain
    detail_gain: f32,
    /// Clamp to `L_3`.
    /// Off in Fine
    clamp_l3: bool,
    /// Feed `w` the minimum of three horizontal gates instead
    min3: bool,
    /// Measure beta over the 5-point cross rather than the center
    cross_beta: bool,
}

impl Params {
    /// Resolve `settings` against what [`calibrate`] measured off the prescan
    fn new(settings: &Settings, cal: &Calibration) -> Self {
        Self {
            c: cal.c,
            ir_ref: cal.ir_ref,
            // The gate is read against this frame's own clear film, `ir_ref`,
            // so how far up the IR channel was exposed cancels out. Nikon Scan
            // meters IR to the same 85% this crate does, and its bias is all
            // there is to add
            theta: settings.bias,
            ramp_bias: cal.ir_ref + density(anchor(settings.margin)) - M,
            ramp_s: 1.0 / settings.ramp,
            w_floor: settings.weight_floor,
            phi: density(anchor(settings.dark_level)),
            eta: settings.dither_range.map(|f| density(anchor(f))),
            alpha: settings.dither,
            gamma: settings.gain,
            a: settings.thresholds,
            detail_gain: settings.detail_gain,
            clamp_l3: settings.lighten_only,
            min3: settings.widen,
            cross_beta: settings.cross_contrast,
        }
    }

    /// `w = clamp(1 + (IR_ref + b - g)s, w_floor, 1)`
    #[inline]
    fn weight(&self, gate: f32) -> f32 {
        (1.0 + (self.ramp_bias - gate) * self.ramp_s).clamp(self.w_floor, 1.0)
    }
}

/// `floor(fraction * M)`
fn anchor(fraction: f32) -> u16 {
    (M * fraction) as u16
}

// ----- density calculations

/// `D(v) = M/16 * log2(v + 1)`
#[inline]
fn density(v: u16) -> f32 {
    (f32::from(v) + 1.0).log2() * (M / 16.0)
}

/// `D` for every 16-bit sample as a 256 KB LUT
static LUT: LazyLock<Box<[f32]>> = LazyLock::new(|| (0..=u16::MAX).map(density).collect());

/// [`LUT`] at a length every `u16` indexes without a bounds check
#[inline(always)]
fn lut() -> &'static [f32; 1 << 16] {
    LUT[..].try_into().expect("one density per sample")
}

/// Least-squares fit of `2^f` over `[0, 1)`, from `f^0` up, within 1.1e-7 of it
const EXP2_FIT: [f32; 7] = [
    1.0,
    0.693_146_8,
    0.240_231_1,
    0.055_478_91,
    0.009_686_188,
    0.001_238_241,
    0.000_218_712_55,
];

/// The exponents [`from_density_scalar`] keeps to, inside the normal `f32` range
const EXP2_LIMIT: f32 = 100.0;

/// `D^-1(d) = 2^(16d/M) - 1` as a 16-bit sample, in arithmetic and not `exp2f`, so a loop of it vectorizes
#[inline(always)]
fn from_density_scalar(d: f32) -> u16 {
    let x = (d * (16.0 / M)).clamp(-EXP2_LIMIT, EXP2_LIMIT);
    let n = nearest(x);
    let n = if n > x { n - 1.0 } else { n };
    let fit = EXP2_FIT.iter().rev().fold(0.0, |acc, &k| acc * (x - n) + k);
    // `2^n` from its biased exponent, which is the mantissa of `MAGIC + n + bias`
    let scale =
        f32::from_bits(integer(n + (f32::MAX_EXP - 1) as f32) << (f32::MANTISSA_DIGITS - 1));
    // Rounded half away from zero, as `round` does
    let v = (fit * scale - 1.0).clamp(0.0, M);
    let n = nearest(v);
    integer(if v - n == 0.5 { n + 1.0 } else { n }) as u16
}

/// `1.5 * 2^23`, where a float's last mantissa bit is 1 for any whole number within `2^22` of it
const ROUNDER: f32 = 1.5 * MAGIC;

/// `v` to the nearest whole number, ties to even, for `|v| < 2^22`. SSE2 has no vector instruction for `round`
#[inline(always)]
fn nearest(v: f32) -> f32 {
    (ROUNDER + v) - ROUNDER
}

/// `2^23`, where a float's last mantissa bit is 1
const MAGIC: f32 = (1u32 << (f32::MANTISSA_DIGITS - 1)) as f32;

/// The whole number `v` in `[0, 2^23)` as an integer. Unlike `as`, it has no saturation, so a loop of it vectorizes
#[inline(always)]
pub(crate) fn integer(v: f32) -> u32 {
    (MAGIC + v).to_bits() - MAGIC.to_bits()
}

/// Step 1: a whole plane of samples in log-density
pub fn to_density(samples: &[u16]) -> Vec<f32> {
    let lut = &*LUT;
    let mut out = vec![0.0f32; samples.len()];
    samples
        .par_chunks(CHUNK)
        .zip(out.par_chunks_mut(CHUNK))
        .for_each(|(src, dst)| {
            for (&s, d) in src.iter().zip(dst) {
                *d = lut[usize::from(s)];
            }
        });
    out
}

// -----  step 2, calibrate

/// The low-resolution view of the frame calibration measures against
pub struct Prescan<'a> {
    pub red: &'a [u16],
    pub ir: &'a [u16],
    pub rows: usize,
    pub cols: usize,
}

/// The IR calibration terms measured off a prescan
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass,
    pyo3::pyclass(
        name = "DustCalibration",
        frozen,
        get_all,
        eq,
        from_py_object,
        module = "nkscan"
    )
)]
pub struct Calibration {
    /// R->IR leakage slope
    pub c: f32,
    /// Clear-film IR density with that leakage removed
    pub ir_ref: f32,
}

/// Step 2: measure `c` and `IR_ref` from a low-resolution scan of the frame.
///
/// Returns `None` when the prescan holds no clear film to measure against, which would otherwise divide by zero and poison the whole pass.
/// Where no clear tile measures `c`, it uses `settings.default_leakage`.
pub fn calibrate(prescan: &Prescan, settings: &Settings) -> Option<Calibration> {
    // Log-densities from the table, because a copy of each plane in density is twice its size
    let lut = lut();
    let density = |sample: u16| lut[usize::from(sample)];

    // 1. The two reference levels, IR^2-weighted so the mean leans toward the clearest pixels
    // Partial sums add up in order, so the threads do not change a bit of the result
    let sums: Vec<(f64, f64, f64)> = prescan
        .ir
        .par_chunks(CHUNK)
        .zip(prescan.red.par_chunks(CHUNK))
        .map(|(ir, red)| {
            // Find all the "clear" film by thresholding from the clear level
            ir.iter()
                .zip(red)
                .filter(|&(&ir, _)| f32::from(ir) > settings.clear_level)
                .fold((0.0, 0.0, 0.0), |(num_r, num_ir, den), (&ir, &red)| {
                    let w = f64::from(ir) * f64::from(ir);
                    (
                        num_r + w * f64::from(density(red)),
                        num_ir + w * f64::from(density(ir)),
                        den + w,
                    )
                })
        })
        .collect();
    let (num_r, num_ir, den) = sums
        .iter()
        .fold((0.0, 0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1, a.2 + b.2));

    if den == 0.0 {
        return None;
    }
    // Average red density of the IR-clear pixels
    let r_ref = (num_r / den) as f32;
    // Average IR density of the same, but contaminated with red leakage
    let ir_raw = (num_ir / den) as f32;

    // 2. The dye->IR crosstalk, a weighted least-squares slope over the 4x4 quadrants of every 8x8 tile that is clear film all the way through
    let cols = prescan.cols;
    let col_tiles = prescan.cols / 8;
    let slopes = |tile: usize| {
        let (row0, col0) = ((tile / col_tiles) * 8, (tile % col_tiles) * 8);
        let idx = |dy: usize, dx: usize| (row0 + dy) * cols + (col0 + dx);
        let mut quadrants: [Option<(f32, f32)>; 4] = [None; 4];

        // Only process 8x8 tiles that are "clear", so any variation inside one has to be dye rather than dust
        if (0..8)
            .all(|dy| (0..8).all(|dx| f32::from(prescan.ir[idx(dy, dx)]) > settings.clear_level))
        {
            let (mut tile_r, mut tile_ir, mut tile_raw_ir) = (0.0f32, 0.0f32, 0.0f32);
            for dy in 0..8 {
                for dx in 0..8 {
                    let i = idx(dy, dx);
                    tile_r += density(prescan.red[i]);
                    tile_ir += density(prescan.ir[i]);
                    tile_raw_ir += f32::from(prescan.ir[i]);
                }
            }

            // The four 4x4 quadrants (subtiles) of the 8x8 tile
            let corners = [(0, 0), (0, 4), (4, 0), (4, 4)];
            for (slot, (dy0, dx0)) in quadrants.iter_mut().zip(corners) {
                let (mut q_r, mut q_ir) = (0.0f32, 0.0f32);
                for dy in 0..4 {
                    for dx in 0..4 {
                        let i = idx(dy0 + dy, dx0 + dx);
                        q_r += density(prescan.red[i]);
                        q_ir += density(prescan.ir[i]);
                    }
                }
                let delta_r = q_r / 16.0 - tile_r / 64.0;
                let delta_ir = q_ir / 16.0 - tile_ir / 64.0;
                let slope = delta_ir / delta_r;
                // Throw out the obvious outliers
                if slope.is_finite() && slope.abs() <= settings.leakage_limit {
                    *slot = Some((slope, delta_r * delta_r * tile_raw_ir * tile_raw_ir));
                }
            }
        }
        quadrants.into_iter().flatten()
    };
    // 3. Weighted average of the surviving quadrant slopes, one partial sum to a row of tiles
    let sums: Vec<(f64, f64)> = (0..prescan.rows / 8)
        .into_par_iter()
        .map(|row| {
            (row * col_tiles..(row + 1) * col_tiles)
                .flat_map(slopes)
                .fold((0.0, 0.0), |(num, den), (slope, weight)| {
                    (
                        num + f64::from(slope) * f64::from(weight),
                        den + f64::from(weight),
                    )
                })
        })
        .collect();
    let (num, den) = sums.iter().fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));

    let c = match den > 0.0 {
        true => (num / den) as f32,
        false => settings.default_leakage,
    };

    Some(Calibration {
        c,
        ir_ref: (ir_raw - c * r_ref) / (1.0 - c),
    })
}

/// About how many pixels calibration wants to measure over
const PRESCAN_PIXELS: usize = 2_500_000;

/// Every `step`th pixel of a plane, which is all calibration needs
fn decimate(plane: &[u16], cols: usize, step: usize) -> Vec<u16> {
    let rows = plane.len() / cols;
    let mut out = Vec::with_capacity((rows / step) * (cols / step));
    for y in (0..rows - rows % step).step_by(step) {
        for x in (0..cols - cols % step).step_by(step) {
            out.push(plane[y * cols + x]);
        }
    }
    out
}

/// [`calibrate`] off a full frame, on a decimated copy of it
///
/// `None` where the frame has no clear film at all
pub fn calibrate_frame(
    red: &[u16],
    ir: &[u16],
    rows: usize,
    cols: usize,
    settings: &Settings,
) -> Option<Calibration> {
    if rows == 0 || cols == 0 {
        return None;
    }
    let step = ((rows * cols) / PRESCAN_PIXELS).isqrt().max(1);
    let decimated = calibrate(
        &Prescan {
            red: &decimate(red, cols, step),
            ir: &decimate(ir, cols, step),
            rows: rows / step,
            cols: cols / step,
        },
        settings,
    );
    decimated.or_else(|| {
        // A frame with little clear film can have none left after decimation while the full pass still has plenty
        warn!("no clear film in the decimated prescan, calibrating off the whole frame");
        calibrate(
            &Prescan {
                red,
                ir,
                rows,
                cols,
            },
            settings,
        )
    })
}

// ----- Steps 3 to 9, one band of rows at a time, which fits in cache because no step reads more than a few rows away

/// Rows one task cleans
const BAND: usize = 32;

/// Bands to clean for each thread before their pixels go into the planes. A smaller
/// batch uses less memory, but the threads wait for each other more times
const BATCH: usize = 4;

/// The columns a tile reads at most, so a band's working rows fit in L2
const SPAN: usize = 256;

/// Columns a tile reads past each side: a level's reach, the cross of neighbors and the minimum of three
const COL_HALO: usize = REACH + 2;

/// How far a pyramid level reaches past the pixel on any side, which the 9x9 box sets
const REACH: usize = 4;

/// How far the dark test of step 5 reaches past the pixel on any side
const DARK_REACH: usize = 4;

/// Rows a band reads past each edge: a level's reach and one more for the cross of neighbors
const HALO: usize = REACH + 1;

/// What each pyramid level sums per pixel: `w`, `w·g`, and `w·D` of each color
const QUANTITIES: usize = 5;

/// The levels that sum a neighborhood: the 9x9 and 5x5 boxes and the tent. Level 3 is the pixel alone
const SUMMED: usize = 3;

/// The rows the ring keeps, as tall as the 9x9 box
const RING: usize = 2 * REACH + 1;

/// The rows of one ring slot: each quantity, then the density of each color
const SLOT_ROWS: usize = QUANTITIES + 3;

/// The cells of a box, which is the total of its kernel
const fn cells(spans: &[(i32, i32, i32)]) -> f32 {
    let mut n = 0;
    let mut i = 0;
    while i < spans.len() {
        n += spans[i].2 - spans[i].1 + 1;
        i += 1;
    }
    n as f32
}

/// The total of the tent's kernel
const fn tent_total() -> f32 {
    let s = TENT[0] + TENT[1] + TENT[2];
    s * s
}

/// Each summed level's kernel total, which turns its sum of weights into `C_l`
const KERNEL_TOTAL: [f32; SUMMED] = [cells(&LEVEL0), cells(&LEVEL1), tent_total()];

/// The planes a tile reads, and the columns it covers
struct Frame<'a> {
    ir: &'a [u16],
    colors: [&'a [u16]; 3],
    rows: usize,
    /// The columns the tile reads, its own and its halo
    cols: usize,
    /// The columns of the frame
    pitch: usize,
    /// The frame column of the tile's first column
    left: usize,
    /// The tile's own columns, which it rebuilds
    own: std::ops::Range<usize>,
}

impl Frame<'_> {
    /// The tile's columns of row `r` of `plane`
    #[inline(always)]
    fn row<'p>(&self, plane: &'p [u16], r: usize) -> &'p [u16] {
        &plane[r * self.pitch + self.left..][..self.cols]
    }
}

/// A band's own rows `r0..` of the gate and the weight
struct Local<'a> {
    g: &'a [Padded],
    w: &'a [Padded],
    r0: usize,
}

/// What one band rebuilt: offsets into its rows, and the new samples there
#[derive(Default)]
struct Rebuilt {
    at: Vec<u32>,
    rgb: Vec<[u16; 3]>,
}

/// One row of a tile at the widest tile's width, so a loop over it needs no bounds checks
type Row = [f32; SPAN];

/// A padded row's length: `REACH` zeros before the row and `3 * REACH` after it, so a loop ends on a whole vector
const PADDED: usize = SPAN + 4 * REACH;

/// A row with zeros either side
type Padded = [f32; PADDED];

/// A row one column wider either side, which repeats its edge column
type Edged = [f32; SPAN + 2];

/// The row past the frame, which adds nothing
static ZEROS: Row = [0.0; SPAN];

/// The factor of the quantity `w` itself
static ONES: Padded = [1.0; PADDED];

/// The padded row past the frame
static PADDED_ZEROS: Padded = [0.0; PADDED];

/// The row inside a padded one
#[inline(always)]
fn inner(row: &Padded) -> &Row {
    row[REACH..][..SPAN].try_into().expect("a row")
}

/// A tile's working rows, kept from tile to tile
#[derive(Default)]
struct Scratch {
    /// Steps 3 and 4 over the band's rows and halo, zero past both ends
    g: Vec<Padded>,
    w: Vec<Padded>,
    /// `g < phi` over the same rows
    dark: Vec<u8>,
    /// `dark` over 9 columns, over the same rows
    row_dark: Vec<u8>,
    /// `dark` over 9 rows, for one row
    col_dark: Vec<u8>,
    /// Whether step 5 keeps each pixel of one row
    keep: Vec<u8>,
    /// The pixels step 5 keeps, as frame indices
    mask: Vec<u32>,
    /// The quantities and densities of the last 9 rows, `[row % 9][quantity, then channel]`, zero past both ends
    ring: Vec<Padded>,
    /// One row rebuilt at every column, `[channel]`
    dense: Vec<Row>,
    /// The masked pixels of one row
    lanes: Lanes,
    /// The level sums of two rows, `[row % 2][level][quantity]`
    sums: Vec<Row>,
    /// What the level sums sum down before they sum across
    down: Option<Box<Down>>,
    /// The gate pyramid of three rows, `[row % 3][level]`
    p: Vec<Edged>,
}

/// Steps 3 and 4 over the frame's rows `r0..r1`
#[inline(always)]
fn gate_and_weigh(
    f: &Frame,
    p: &Params,
    g: &mut Vec<Padded>,
    w: &mut Vec<Padded>,
    r0: usize,
    r1: usize,
) {
    let (cols, lut) = (f.cols, lut());
    // Densities add, so killing the dye is a subtraction, not a division
    let (c, inv_c) = (p.c, 1.0 / (1.0 - p.c));
    g.resize(r1 - r0, PADDED_ZEROS);
    // A loop, not a closure, so it runs with the CPU features of its caller
    for (r, g) in (r0..r1).zip(g.iter_mut()) {
        let g = &mut g[REACH..][..cols];
        for ((g, &ir), &red) in g.iter_mut().zip(f.row(f.ir, r)).zip(f.row(f.colors[0], r)) {
            *g = (lut[usize::from(ir)] - c * lut[usize::from(red)]) * inv_c - p.theta;
        }
    }
    w.resize(g.len(), PADDED_ZEROS);
    for (g, w) in g.iter().zip(w.iter_mut()) {
        let (g, w) = (&g[REACH..][..cols], &mut w[REACH..][..cols]);
        if !p.min3 {
            for (&g, w) in g.iter().zip(w) {
                *w = p.weight(g);
            }
            continue;
        }
        // The two edge columns repeat themselves, which leaves the interior as three flat slices
        let last = cols - 1;
        for x in [0, last] {
            w[x] = p.weight(g[x.saturating_sub(1)].min(g[x]).min(g[(x + 1).min(last)]));
        }
        if cols >= 3 {
            let (lo, mid, hi) = (&g[..cols - 2], &g[1..last], &g[2..]);
            for (((&lo, &mid), &hi), w) in lo.iter().zip(mid).zip(hi).zip(&mut w[1..last]) {
                *w = p.weight(lo.min(mid).min(hi));
            }
        }
    }
}

/// Step 5: the pixels of rows `y0..y1` to rebuild, those not dark across 9 columns 4 rows away or 9 rows 4 columns away
#[inline(always)]
fn decide(f: &Frame, p: &Params, s: &mut Scratch, r0: usize, y0: usize, y1: usize) {
    let (rows, cols) = (f.rows, f.cols);
    let Scratch {
        g,
        w,
        dark,
        row_dark,
        col_dark,
        keep,
        mask,
        ..
    } = s;
    keep.resize(cols, 0);
    col_dark.clear();
    col_dark.resize(cols + 2 * DARK_REACH, 1);
    dark.clear();
    for g in g.iter() {
        dark.extend(g[REACH..][..cols].iter().map(|&g| u8::from(g < p.phi)));
    }

    // Past both ends counts as dark, so a window at an edge is a full one. Each pass doubles the run it ANDs
    row_dark.clear();
    row_dark.resize(dark.len(), 0);
    for (src, dst) in dark.chunks_exact(cols).zip(row_dark.chunks_exact_mut(cols)) {
        let padded = &mut col_dark[..cols + 2 * DARK_REACH];
        padded[..DARK_REACH].fill(1);
        padded[DARK_REACH..DARK_REACH + cols].copy_from_slice(src);
        let mut width = 1;
        while width < 2 * DARK_REACH {
            for x in 0..padded.len() - width {
                padded[x] &= padded[x + width];
            }
            width *= 2;
        }
        // `padded[x]` is now `src[x - 4..x + 4]`, and the ninth column completes it
        for (x, d) in dst.iter_mut().enumerate() {
            *d = padded[x] & *src.get(x + DARK_REACH).unwrap_or(&1);
        }
    }

    let local = |r: usize| (r - r0) * cols..(r - r0 + 1) * cols;
    let (own, n) = (f.own.clone(), f.own.len());
    mask.clear();
    for y in y0..y1 {
        // The edge columns repeat for `DARK_REACH` columns, so the two sides of `x` are `x` and `x + 2 * DARK_REACH`
        let sides = &mut col_dark[..cols + 2 * DARK_REACH];
        sides.fill(1);
        for r in y.saturating_sub(DARK_REACH)..=(y + DARK_REACH).min(rows - 1) {
            for (d, &s) in sides[DARK_REACH..].iter_mut().zip(&dark[local(r)]) {
                *d &= s;
            }
        }
        let (first, last) = (sides[DARK_REACH], sides[DARK_REACH + cols - 1]);
        sides[..DARK_REACH].fill(first);
        sides[DARK_REACH + cols..].fill(last);
        let (left, right) = (
            &sides[own.start..][..n],
            &sides[own.start + 2 * DARK_REACH..][..n],
        );
        let above = &row_dark[local(y.saturating_sub(DARK_REACH))][own.clone()];
        let below = &row_dark[local((y + DARK_REACH).min(rows - 1))][own.clone()];
        let w = &inner(&w[y - r0])[own.clone()];
        let keep = &mut keep[..n];
        for x in 0..n {
            let clear = above[x] | below[x] | left[x] | right[x] == 0;
            keep[x] = u8::from(clear & !(p.clamp_l3 & (w[x] >= 1.0)));
        }
        // 64 columns to a word, so a run of unkept ones costs one test
        let base = (y * f.pitch + f.left + own.start) as u32;
        for (k, chunk) in keep.chunks(64).enumerate() {
            let mut bits = 0u64;
            for (b, &kept) in chunk.iter().enumerate() {
                bits |= u64::from(kept) << b;
            }
            while bits != 0 {
                mask.push(base + (k * 64) as u32 + bits.trailing_zeros());
                bits &= bits - 1;
            }
        }
    }
}

/// The quantities of input row `r` into its ring slot, `[quantity]`, then its densities, `[channel]`
#[inline(always)]
fn row_quantities(f: &Frame, local: &Local, slot: &mut [Padded], r: usize) {
    let (cols, lut) = (f.cols, lut());
    let k = r - local.r0;
    let (quantities, densities) = slot[..SLOT_ROWS].split_at_mut(QUANTITIES);
    for (plane, density) in f.colors.iter().zip(densities.iter_mut()) {
        for (d, &v) in density[REACH..][..cols].iter_mut().zip(f.row(plane, r)) {
            *d = lut[usize::from(v)];
        }
    }
    // The weight is zero past both ends, so every quantity is
    let w = &local.w[k];
    for (qty, out) in quantities.iter_mut().enumerate() {
        let factor = match qty {
            0 => &ONES,
            1 => &local.g[k],
            _ => &densities[qty - 2],
        };
        for i in 0..PADDED {
            out[i] = w[i] * factor[i];
        }
    }
}

/// The rows `v[REACH + dy]` an octagon sums down at `x`: `wide[k - 1]` sums the rows `k` or more columns wide
#[inline(always)]
fn octagon_down<S: Simd>(
    simd: S,
    spans: &[(i32, i32, i32)],
    v: &[S::f32s; RING],
    wide: &mut [Padded; REACH],
    x: usize,
) {
    let mut reach = 0;
    for &(_, _, r) in spans {
        reach = reach.max(r as usize);
    }
    let mut sum = S::f32s::splat(simd, 0.0);
    for k in (1..=reach).rev() {
        for &(dy, _, r) in spans {
            if r as usize == k {
                sum += v[REACH.wrapping_add_signed(dy as isize)];
            }
        }
        sum.store_slice(&mut wide[k - 1][x..][..S::f32s::LEN]);
    }
}

/// The octagon `spans` across the sums of [`octagon_down`]: column offset `dx` uses the rows for `max(|dx|, 1)`
#[inline(always)]
fn octagon_across<S: Simd>(
    simd: S,
    spans: &[(i32, i32, i32)],
    wide: &[Padded; REACH],
    out: &mut Row,
) {
    let mut reach = 0;
    for &(_, _, r) in spans {
        reach = reach.max(r as usize);
    }
    let n = S::f32s::LEN;
    for x in (0..SPAN).step_by(n) {
        let mut sum = S::f32s::splat(simd, 0.0);
        for dx in -(reach as isize)..=reach as isize {
            let row = &wide[dx.unsigned_abs().max(1) - 1];
            sum += S::f32s::from_slice(simd, &row[(x + REACH).wrapping_add_signed(dx)..][..n]);
        }
        sum.store_slice(&mut out[x..][..n]);
    }
}

/// `TENT` over three vectors, as products added in order so that every vector width gives the same sums
#[inline(always)]
fn tent<S: Simd>(simd: S, a: S::f32s, b: S::f32s, c: S::f32s) -> S::f32s {
    let w = |t: f32| S::f32s::splat(simd, t);
    w(TENT[0]) * a + w(TENT[1]) * b + w(TENT[2]) * c
}

/// The level sums of row `y`, `[level][quantity]`. All levels sum down together, so each ring row is read once
#[inline(always)]
fn level_sums<S: Simd>(
    simd: S,
    ring: &[Padded],
    down: &mut Down,
    out: &mut [Row],
    r0: usize,
    r1: usize,
    y: usize,
) {
    let n = S::f32s::LEN;
    for qty in 0..QUANTITIES {
        let mut rows: [&Padded; RING] = [&PADDED_ZEROS; RING];
        for (i, row) in rows.iter_mut().enumerate() {
            if let Some(r) = (y + i).checked_sub(REACH).filter(|r| (r0..r1).contains(r)) {
                *row = &ring[(r % RING) * SLOT_ROWS + qty];
            }
        }
        let Down { wide, tent: across } = down;
        let [box9, box5] = wide;
        for x in (0..PADDED).step_by(n) {
            let v = rows.map(|row| S::f32s::from_slice(simd, &row[x..][..n]));
            octagon_down(simd, &LEVEL0, &v, box9, x);
            octagon_down(simd, &LEVEL1, &v, box5, x);
            tent(simd, v[REACH - 1], v[REACH], v[REACH + 1]).store_slice(&mut across[x..][..n]);
        }
        octagon_across(simd, &LEVEL0, box9, &mut out[qty]);
        octagon_across(simd, &LEVEL1, box5, &mut out[QUANTITIES + qty]);
        let row = &mut out[2 * QUANTITIES + qty];
        for x in (0..SPAN).step_by(n) {
            let at = |dx: usize| S::f32s::from_slice(simd, &across[REACH + x - 1 + dx..][..n]);
            tent(simd, at(0), at(1), at(2)).store_slice(&mut row[x..][..n]);
        }
    }
}

/// What the level sums sum down before they sum across
struct Down {
    /// [`octagon_down`] of the 9x9 and the 5x5 box
    wide: [[Padded; REACH]; 2],
    /// The tent's rows weighted
    tent: Padded,
}

/// The gate pyramid of a row of level sums and its gate `g`, `[level]`
#[inline(always)]
fn gate_pyramid(sums: &[Row], g: &Row, p: &mut [Edged], cols: usize) {
    for (level, p) in p[..=SUMMED].iter_mut().enumerate() {
        if level == SUMMED {
            p[1..=SPAN].copy_from_slice(g);
        } else {
            let (w, wg) = (&sums[level * QUANTITIES], &sums[level * QUANTITIES + 1]);
            for x in 0..SPAN {
                // Divided whether or not it is kept, so the loop needs no masked loads
                let ratio = wg[x] / w[x];
                p[x + 1] = if w[x] > 0.0 { ratio } else { 0.0 };
            }
        }
        (p[0], p[cols + 1]) = (p[1], p[cols]);
    }
}

/// What the rebuild of one row reads
#[derive(Clone, Copy)]
struct RowView<'a> {
    /// The level sums, `[level][quantity]`
    sums: [[&'a Row; QUANTITIES]; SUMMED],
    /// The gate pyramids above, here, below, left and right, `[neighbor][level]`. Past the frame, this one repeats
    pyramids: [[&'a Row; SUMMED + 1]; 5],
    /// The weight, level 3 of `C`
    w: &'a Row,
    /// The densities, level 3 of `L`
    density: [&'a Row; 3],
}

/// Uniform `[0, 1)`, fixed per (pixel, channel).
///
/// NOTE: we're not using a real RNG for perf reasons.
/// https://xkcd.com/221/
#[inline(always)]
fn uniform(pixel: usize, channel: usize) -> f32 {
    let mut x = (pixel as u64) << 2 | channel as u64;
    // Stafford's Mix13
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    // 24 bits fit an i32, which converts to f32 in one instruction on every vector width
    ((x ^ (x >> 31)) & 0x00ff_ffff) as i32 as f32 / (1u32 << 24) as f32
}

#[inline(always)]
/// The dither of `x` at amplitude `alpha`, from `u`, its [`uniform`]
fn dither(x: f32, u: f32, alpha: f32, eta: [f32; 2]) -> f32 {
    let [lo, hi] = eta;
    let envelope = 4.0 / (hi - lo).powi(2) * (x - lo) * (hi - x);
    let d = envelope * (u - 0.5) * alpha * x;
    // Selected rather than branched, so the masked pixels of a row run in vector lanes
    let inside = (x > lo) & (x < hi) & (x + d > lo) & (x + d < hi);
    if inside { d } else { 0.0 }
}

/// The rebuilt densities of the columns `x..` before dither, one vector of each channel
#[inline(always)]
fn rebuild_at<S: Simd, const CROSS: bool>(
    simd: S,
    p: &Params,
    v: &RowView,
    x: usize,
) -> [S::f32s; 3] {
    let n = S::f32s::LEN;
    let at = |row: &Row| S::f32s::from_slice(simd, &row[x..][..n]);
    let splat = |k: f32| S::f32s::splat(simd, k);
    let zero = splat(0.0);
    let pyramid = |neighbor: usize| v.pyramids[neighbor].map(&at);

    // The four normalized convolutions: `C_l` the confidence mass, `P_l` the gate pyramid, `L_l` per channel
    let mut c = [zero; 4];
    let mut gate = pyramid(1);
    let mut l = [[zero; 4]; 3];
    for level in 0..SUMMED {
        let w = at(v.sums[level][0]);
        let inv = w.simd_gt(zero).select(splat(1.0) / w, zero);
        c[level] = w * splat(1.0 / KERNEL_TOTAL[level]);
        gate[level] = at(v.sums[level][1]) * inv;
        for (ch, l) in l.iter_mut().enumerate() {
            l[level] = at(v.sums[level][2 + ch]) * inv;
        }
    }
    c[3] = at(v.w);
    for (l, density) in l.iter_mut().zip(v.density) {
        l[3] = at(density);
    }

    let mut lo = [zero; 4];
    let mut hi = [zero; 4];
    for level in 1..=3 {
        lo[level] = gate[level] - gate[level - 1];
        hi[level] = lo[level];
    }
    // Left, right, above and below, by index, so the loop unrolls
    if CROSS {
        for neighbor in [3, 4, 0, 2] {
            let n = pyramid(neighbor);
            for level in 1..=3 {
                let d = n[level] - n[level - 1];
                (lo[level], hi[level]) = (lo[level].min_precise(d), hi[level].max_precise(d));
            }
        }
    }

    let mut out = [zero; 3];
    for (ch, out) in out.iter_mut().enumerate() {
        // the blurred base plus the light the 9x9 window lost
        let mut a = l[ch][0] + splat(p.gamma[ch]) * (splat(p.ir_ref) - gate[0]);

        // Each detail band past the IR contrast, scaled by how much clean film the estimate used
        for level in 1..=3 {
            let detail = (l[ch][level] - l[ch][level - 1]) * splat(p.detail_gain);
            let (a_hi, a_lo) = p.a[ch][level - 1];
            let (a_hi, a_lo) = (splat(a_hi), splat(a_lo));
            // A band entirely below zero swaps them, so the larger coefficient always scales the edge further from zero
            let below = hi[level].simd_lt(zero);
            let (a_lo, a_hi) = (below.select(a_hi, a_lo), below.select(a_lo, a_hi));
            let (lo_t, hi_t) = (a_lo * lo[level], a_hi * hi[level]);
            // `Settings::check` keeps `a_hi >= a_lo`, so `lo_t <= hi_t` and one term at most is not zero
            let r = (detail - lo_t).min_precise(zero) + (detail - hi_t).max_precise(zero);
            let confidence = match level {
                1 => (splat(2.0) * c[1]).min_precise(splat(1.0)),
                2 => c[2],
                _ => c[3] * c[3],
            };
            a += r * confidence;
        }
        *out = a;
    }
    out
}

/// Rebuild row `y` into `dense` in vector lanes, then copy its masked pixels into `lanes`
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn rebuild_row<S: Simd>(
    simd: S,
    f: &Frame,
    p: &Params,
    v: &RowView,
    dense: &mut [Row],
    lanes: &mut Lanes,
    mask: &[u32],
    next: &mut usize,
    y: usize,
) {
    let cols = f.cols;
    let row = y * f.pitch + f.left;
    let end = (row + cols) as u32;
    if mask.get(*next).is_none_or(|&i| i >= end) {
        return;
    }
    let [red, green, blue] = dense.get_disjoint_mut([0, 1, 2]).expect("three channels");
    // A constant in each, so neither loop loads the neighbors it does not use
    let n = S::f32s::LEN;
    for x in (0..SPAN).step_by(n) {
        let rgb = if p.cross_beta {
            rebuild_at::<S, true>(simd, p, v, x)
        } else {
            rebuild_at::<S, false>(simd, p, v, x)
        };
        for (out, rgb) in [&mut *red, &mut *green, &mut *blue].into_iter().zip(rgb) {
            rgb.store_slice(&mut out[x..][..n]);
        }
    }

    // The masked pixels into lanes, which the band finishes all at once
    let start = *next;
    while *next < mask.len() && mask[*next] < end {
        *next += 1;
    }
    let samples = [
        f.row(f.colors[0], y),
        f.row(f.colors[1], y),
        f.row(f.colors[2], y),
    ];
    lanes.fill(
        &mask[start..*next],
        [red, green, blue],
        v.density,
        samples,
        row,
    );
}

/// The lanes [`finish_lanes`] takes at once
const CHUNK_LANES: usize = 64;

/// The masked pixels of a band, one lane each, `[channel][lane]`
#[derive(Default)]
struct Lanes {
    /// The pixels, as frame indices
    i: Vec<u32>,
    /// The rebuilt density before dither
    a: [Vec<f32>; 3],
    /// The density as scanned
    scanned: [Vec<f32>; 3],
    /// The sample as scanned
    sample: [Vec<u16>; 3],
    /// The [`uniform`] of each pixel and channel
    u: [Vec<f32>; 3],
    /// The sample rebuilt
    rgb: [Vec<u16>; 3],
    /// Whether the clamp kept the pixel
    keep: Vec<bool>,
}

impl Lanes {
    /// Empty, for a new band
    fn clear(&mut self) {
        self.i.clear();
        for ch in 0..3 {
            self.a[ch].clear();
            self.scanned[ch].clear();
            self.sample[ch].clear();
        }
    }

    /// Gather `pixels` of the row that starts at frame index `row`, whose samples are `samples`
    #[inline(always)]
    fn fill(
        &mut self,
        pixels: &[u32],
        dense: [&mut Row; 3],
        density: [&Row; 3],
        samples: [&[u16]; 3],
        row: usize,
    ) {
        let (start, n) = (self.i.len(), pixels.len());
        self.i.extend_from_slice(pixels);
        for ch in 0..3 {
            // The row's samples at a fixed width, so a column indexes it as it does the others
            let mut sampled = [0; SPAN];
            sampled[..samples[ch].len()].copy_from_slice(samples[ch]);
            self.a[ch].resize(start + n, 0.0);
            self.scanned[ch].resize(start + n, 0.0);
            self.sample[ch].resize(start + n, 0);
            let lanes = self.a[ch][start..]
                .iter_mut()
                .zip(&mut self.scanned[ch][start..]);
            for ((&i, (a, scanned)), sample) in
                pixels.iter().zip(lanes).zip(&mut self.sample[ch][start..])
            {
                // Below `SPAN` already, which the remainder shows the compiler
                let x = (i as usize - row) % SPAN;
                (*a, *scanned, *sample) = (dense[ch][x], density[ch][x], sampled[x]);
            }
        }
    }

    /// Dither, clamp if `CLAMP` and back to linear, step 9, in every lane
    #[inline(always)]
    fn finish<const CLAMP: bool>(&mut self, p: &Params) {
        // Whole chunks, the lanes past the last pixel left zero and unread
        let n = self.i.len().next_multiple_of(CHUNK_LANES);
        self.i.resize(n, 0);
        for ch in 0..3 {
            self.a[ch].resize(n, 0.0);
            self.scanned[ch].resize(n, 0.0);
            self.sample[ch].resize(n, 0);
            self.u[ch].resize(n, 0.0);
            self.rgb[ch].resize(n, 0);
        }
        self.keep.resize(n, false);
        let [u0, u1, u2] = &mut self.u;
        let [r, g, b] = &mut self.rgb;
        finish_lanes::<CLAMP>(
            p.eta,
            p.alpha,
            &self.i,
            [&self.a[0], &self.a[1], &self.a[2]],
            [&self.scanned[0], &self.scanned[1], &self.scanned[2]],
            [&self.sample[0], &self.sample[1], &self.sample[2]],
            [u0, u1, u2],
            [r, g, b],
            &mut self.keep,
        );
    }
}

/// [`Lanes::finish`] over separate slices, so the compiler knows the stores touch none of the loads
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn finish_lanes<const CLAMP: bool>(
    eta: [f32; 2],
    alpha: [f32; 3],
    i: &[u32],
    a: [&[f32]; 3],
    scanned: [&[f32]; 3],
    sample: [&[u16]; 3],
    u: [&mut [f32]; 3],
    rgb: [&mut [u16]; 3],
    keep: &mut [bool],
) {
    // The hash in a loop of its own, which vectorizes where the whole step would not
    let [u0, u1, u2] = u;
    for (ch, u) in [&mut *u0, &mut *u1, &mut *u2].into_iter().enumerate() {
        for (u, &i) in u.iter_mut().zip(i) {
            *u = uniform(i as usize, ch);
        }
    }
    let [r, g, b] = rgb;
    let (r, g, b) = (
        r.as_chunks_mut::<CHUNK_LANES>().0,
        g.as_chunks_mut::<CHUNK_LANES>().0,
        b.as_chunks_mut::<CHUNK_LANES>().0,
    );
    let keep = keep.as_chunks_mut::<CHUNK_LANES>().0;
    // A chunk of fixed length at a time, so no lane needs a bounds check
    for c in 0..i.len() / CHUNK_LANES {
        let u: [&[f32; CHUNK_LANES]; 3] = [
            &u0.as_chunks().0[c],
            &u1.as_chunks().0[c],
            &u2.as_chunks().0[c],
        ];
        let a: [&[f32; CHUNK_LANES]; 3] = [
            &a[0].as_chunks().0[c],
            &a[1].as_chunks().0[c],
            &a[2].as_chunks().0[c],
        ];
        let scanned: [&[f32; CHUNK_LANES]; 3] = [
            &scanned[0].as_chunks().0[c],
            &scanned[1].as_chunks().0[c],
            &scanned[2].as_chunks().0[c],
        ];
        let sample: [&[u16; CHUNK_LANES]; 3] = [
            &sample[0].as_chunks().0[c],
            &sample[1].as_chunks().0[c],
            &sample[2].as_chunks().0[c],
        ];
        let (r, g, b, keep) = (&mut r[c], &mut g[c], &mut b[c], &mut keep[c]);
        for j in 0..CHUNK_LANES {
            let mut acc = [a[0][j], a[1][j], a[2][j]];
            for (ch, acc) in acc.iter_mut().enumerate() {
                *acc += dither(*acc, u[ch][j], alpha[ch], eta);
            }
            keep[j] = !CLAMP | ((acc[0] > 0.0) & (acc[1] > 0.0) & (acc[2] > 0.0));
            let mut out = [0; 3];
            for (ch, (&acc, out)) in acc.iter().zip(&mut out).enumerate() {
                // In Normal a rebuilt pixel never comes out darker than it scanned
                let acc = if CLAMP { acc.max(scanned[ch][j]) } else { acc };
                let s = from_density_scalar(acc);
                *out = if CLAMP { s.max(sample[ch][j]) } else { s };
            }
            [r[j], g[j], b[j]] = out;
        }
    }
}

/// What the rebuild of row `y` reads. `below` says if the frame has a row below it
#[inline(always)]
fn row_view<'a>(
    local: &Local<'a>,
    sums: &'a [Row],
    pyramids: &'a [Edged],
    ring: &'a [Padded],
    y: usize,
    below: bool,
) -> RowView<'a> {
    // Loops, not closures, which the compiler may leave out of line and so lose the lengths
    let sums = &sums[(y % 2) * SUMMED * QUANTITIES..];
    let densities = &ring[(y % RING) * SLOT_ROWS + QUANTITIES..][..3];
    let rows = [y.saturating_sub(1), y, if below { y + 1 } else { y }];
    let mut view = RowView {
        sums: [[&ZEROS; QUANTITIES]; SUMMED],
        pyramids: [[&ZEROS; SUMMED + 1]; 5],
        w: inner(&local.w[y - local.r0]),
        density: [&ZEROS; 3],
    };
    for (level, sums_at) in view.sums.iter_mut().enumerate() {
        for (qty, s) in sums_at.iter_mut().enumerate() {
            *s = &sums[level * QUANTITIES + qty];
        }
    }
    // Here, left and right are one row at three offsets
    let offsets = [1, 1, 1, 0, 2];
    for (k, (&r, offset)) in rows.iter().chain(&[y, y]).zip(offsets).enumerate() {
        for (level, p) in view.pyramids[k].iter_mut().enumerate() {
            let edged = &pyramids[(r % 3) * (SUMMED + 1) + level];
            *p = edged[offset..][..SPAN].try_into().expect("a row");
        }
    }
    for (ch, d) in view.density.iter_mut().enumerate() {
        *d = inner(&densities[ch]);
    }
    view
}

/// Steps 3 to 9 over rows `y0..y1`, compiled for the CPU features of `simd`
#[inline(always)]
fn clean_band<S: Simd>(
    simd: S,
    f: &Frame,
    p: &Params,
    s: &mut Scratch,
    y0: usize,
    y1: usize,
    out: &mut Rebuilt,
) {
    let (rows, cols) = (f.rows, f.cols);
    let (r0, r1) = (y0.saturating_sub(HALO), (y1 + HALO).min(rows));
    gate_and_weigh(f, p, &mut s.g, &mut s.w, r0, r1);
    decide(f, p, s, r0, y0, y1);
    if s.mask.is_empty() {
        out.at.clear();
        out.rgb.clear();
        return;
    }

    let Scratch {
        g,
        w,
        mask,
        ring,
        dense,
        lanes,
        sums,
        down,
        p: pyramids,
        ..
    } = s;
    let local = Local { g, w, r0 };
    let (sums_len, pyramid_len) = (SUMMED * QUANTITIES, SUMMED + 1);
    ring.resize(RING * SLOT_ROWS, PADDED_ZEROS);
    let down = down.get_or_insert_with(|| {
        Box::new(Down {
            wide: [[PADDED_ZEROS; REACH]; 2],
            tent: PADDED_ZEROS,
        })
    });
    dense.resize(3, ZEROS);
    sums.resize(2 * sums_len, ZEROS);
    pyramids.resize(3 * pyramid_len, [0.0; SPAN + 2]);
    let (mut next, mut filled) = (0, r0);
    lanes.clear();

    // Each row's sums and pyramid, then the row above it, which now has both neighbors
    for yy in y0.saturating_sub(1)..=y1.min(rows - 1) {
        while filled < r1.min(yy + REACH + 1) {
            row_quantities(
                f,
                &local,
                &mut ring[(filled % RING) * SLOT_ROWS..][..SLOT_ROWS],
                filled,
            );
            filled += 1;
        }
        let slot = &mut sums[(yy % 2) * sums_len..][..sums_len];
        level_sums(simd, ring, down, slot, r0, r1, yy);
        gate_pyramid(
            slot,
            inner(&local.g[yy - r0]),
            &mut pyramids[(yy % 3) * pyramid_len..][..pyramid_len],
            cols,
        );
        if let Some(y) = yy.checked_sub(1).filter(|y| (y0..y1).contains(y)) {
            let view = row_view(&local, sums, pyramids, ring, y, true);
            rebuild_row(simd, f, p, &view, dense, lanes, mask, &mut next, y);
        }
    }
    // The frame's last row has no row below it
    if y1 == rows {
        let y = rows - 1;
        let view = row_view(&local, sums, pyramids, ring, y, false);
        rebuild_row(simd, f, p, &view, dense, lanes, mask, &mut next, y);
    }
    let count = lanes.i.len();
    // A constant in each, so neither loop loads what it does not use
    if p.clamp_l3 {
        lanes.finish::<true>(p);
    } else {
        lanes.finish::<false>(p);
    }
    // Every pixel written, and the count moved only past the kept ones, so no branch
    let start = (y0 * f.pitch) as u32;
    out.at.reserve_exact(count.saturating_sub(out.at.len()));
    out.rgb.reserve_exact(count.saturating_sub(out.rgb.len()));
    out.at.resize(count, 0);
    out.rgb.resize(count, [0; 3]);
    let mut kept = 0;
    let [r, g, b] = [
        &lanes.rgb[0][..count],
        &lanes.rgb[1][..count],
        &lanes.rgb[2][..count],
    ];
    for (j, (&i, &keep)) in lanes.i[..count]
        .iter()
        .zip(&lanes.keep[..count])
        .enumerate()
    {
        (out.at[kept], out.rgb[kept]) = (i - start, [r[j], g[j], b[j]]);
        kept += usize::from(keep);
    }
    out.at.truncate(kept);
    out.rgb.truncate(kept);
}

/// Write what the bands from `first` rebuilt into the planes, `tiles` to a band
fn write_back(
    color: &mut [&mut [u16]; 3],
    rebuilt: &[Rebuilt],
    first: usize,
    tiles: usize,
    cols: usize,
) {
    let band = BAND * cols;
    let [red, green, blue] = color.each_mut().map(|plane| &mut plane[first * band..]);
    (
        red.par_chunks_mut(band),
        green.par_chunks_mut(band),
        blue.par_chunks_mut(band),
        rebuilt.par_chunks(tiles),
    )
        .into_par_iter()
        .for_each(|(red, green, blue, rebuilt)| {
            for rebuilt in rebuilt {
                for (&at, &[r, g, b]) in rebuilt.at.iter().zip(&rebuilt.rgb) {
                    let at = at as usize;
                    (red[at], green[at], blue[at]) = (r, g, b);
                }
            }
        });
}

/// Set `mask` at what the bands from `first` rebuilt, `tiles` to a band
fn mark(mask: &mut [bool], rebuilt: &[Rebuilt], first: usize, tiles: usize, cols: usize) {
    let band = BAND * cols;
    mask[first * band..]
        .par_chunks_mut(band)
        .zip(rebuilt.par_chunks(tiles))
        .for_each(|(mask, rebuilt)| {
            for &at in rebuilt.iter().flat_map(|r| &r.at) {
                mask[at as usize] = true;
            }
        });
}

/// Remove dust from a frame like magic, returning how many pixels it rebuilt
///
/// `mask` gets `true` at each pixel it rebuilt, and no other write. `settings` must pass [`Settings::check`]
///
/// [`calibrate`] measures `cal`, separately so a caller can retry a failed
/// measurement at a different scale, or hold one across a strip the way
/// --lock-ae holds an exposure
pub fn clean(
    mut color: [&mut [u16]; 3],
    ir: &[u16],
    cal: &Calibration,
    rows: usize,
    cols: usize,
    settings: &Settings,
    mut mask: Option<&mut [bool]>,
) -> usize {
    debug_assert!(
        color.iter().all(|c| c.len() == ir.len()),
        "one sample of each color per IR sample"
    );
    debug_assert_eq!(ir.len(), rows * cols, "rows * cols must cover the planes");
    if rows == 0 || cols == 0 {
        return 0;
    }
    let p = Params::new(settings, cal);
    let level = Level::new();

    // Each tile rebuilds `step` columns and reads `SPAN`, a whole number of vectors with `COL_HALO` or more either side
    let tiles = cols.div_ceil(SPAN - 2 * COL_HALO);
    let (step, span) = (cols.div_ceil(tiles), SPAN.min(cols));
    let bands = rows.div_ceil(BAND);
    let batch = (rayon::current_num_threads() * BATCH).min(bands);

    let scratch = Mutex::new(Vec::<Scratch>::new());
    let mut rebuilt = Vec::from_fn(batch * tiles, |_| Rebuilt::default());
    // The next batch reads the last band of this one as it scanned, so that band is written one batch later
    let mut held = Vec::from_fn(tiles, |_| Rebuilt::default());
    let mut count = 0;
    for first in (0..bands).step_by(batch) {
        let rebuilt = &mut rebuilt[..batch.min(bands - first) * tiles];
        let colors = color.each_ref().map(|plane| &**plane);
        // One tile at a time, or the batch waits for the thread that took a long run of them
        rebuilt
            .par_iter_mut()
            .enumerate()
            .with_max_len(1)
            .for_each(|(job, out)| {
                let (y0, x0) = ((first + job / tiles) * BAND, job % tiles * step);
                let x1 = (x0 + step).min(cols);
                let left = x0.saturating_sub(COL_HALO).min(cols - span);
                let f = Frame {
                    ir,
                    colors,
                    rows,
                    cols: span,
                    pitch: cols,
                    left,
                    own: x0 - left..x1 - left,
                };
                let free = scratch.lock().expect("no tile panicked").pop();
                let mut s = free.unwrap_or_default();
                let y1 = (y0 + BAND).min(rows);
                dispatch!(level, simd => clean_band(simd, &f, &p, &mut s, y0, y1, out));
                scratch.lock().expect("no tile panicked").push(s);
            });
        count += rebuilt.iter().map(|r| r.at.len()).sum::<usize>();
        if let Some(mask) = mask.as_deref_mut() {
            mark(mask, rebuilt, first, tiles, cols);
        }

        if first > 0 {
            write_back(&mut color, &held, first - 1, tiles, cols);
        }
        let (ready, last) = rebuilt.split_at_mut(rebuilt.len() - tiles);
        write_back(&mut color, ready, first, tiles, cols);
        held.swap_with_slice(last);
    }
    write_back(&mut color, &held, bands - 1, tiles, cols);
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings ICE uses on a 4000 dpi scan
    fn settings(model: Model, quality: Quality, film: Film) -> Settings {
        let dpi = 4000;
        Settings::new(
            &Options {
                model,
                quality,
                dpi,
            },
            film,
        )
    }

    #[test]
    fn every_profile_passes_the_check_and_a_swapped_threshold_does_not() {
        for model in [Model::Ls9000, Model::Ls5000, Model::Ls50] {
            for quality in [Quality::Normal, Quality::Fine] {
                let mut s = settings(model, quality, Film::Positive);
                assert_eq!(s.check(), Ok(()));
                s.thresholds[1][2] = (1.0, 1.1);
                assert!(s.check().is_err());
            }
        }
    }

    /// Without a clear 8x8 tile to measure it, the leakage is the one ICE keeps for the film
    #[test]
    fn an_unmeasured_leakage_is_the_film_default() {
        let (rows, cols) = (16, 16);
        // Clear and dense pixels alternate, so clear film exists but no tile is clear throughout
        let ir: Vec<u16> = (0..rows * cols)
            .map(|i| {
                if (i / cols + i % cols) % 2 == 0 {
                    50000
                } else {
                    1000
                }
            })
            .collect();
        let red = vec![30000; rows * cols];
        let prescan = Prescan {
            red: &red,
            ir: &ir,
            rows,
            cols,
        };

        for (film, c) in [
            (Film::Positive, 0.14),
            (Film::Kodachrome, 0.14),
            (Film::Negative, 0.17),
            (Film::MonochromeNegative, 0.17),
        ] {
            let cal = calibrate(&prescan, &settings(Model::Ls9000, Quality::Normal, film))
                .expect("clear film");
            assert_eq!(cal.c, c, "{film:?}");
        }
    }

    /// A fixed noise in `[-0.5, 0.5)` per pixel and stream
    fn noise(i: usize, stream: usize) -> f32 {
        uniform(i, stream) - 0.5
    }

    /// Flat film with 1% noise and infrared metered to 85%, crossed by
    /// scratches three columns wide that block `depths` of the light in every
    /// channel. Answers how much of the lost red each scratch got back
    fn recovered(depths: &[f32]) -> Vec<f64> {
        const ROWS: usize = 200;
        const PITCH: usize = 100;
        let cols = PITCH * depths.len();
        let depth = |x: usize| (x % PITCH >= 50 && x % PITCH < 53).then(|| depths[x / PITCH]);

        let scene = [30_000.0, 20_000.0, 15_000.0];
        let truth: [Vec<u16>; 3] = std::array::from_fn(|c| {
            (0..ROWS * cols)
                .map(|i| (scene[c] * (1.0 + 0.01 * noise(i, c))) as u16)
                .collect()
        });
        let mut ir: Vec<u16> = (0..ROWS * cols)
            .map(|i| (M * 0.85 * (1.0 + 0.01 * noise(i, 3))) as u16)
            .collect();
        let mut planes = truth.clone();
        for i in 0..ROWS * cols {
            if let Some(d) = depth(i % cols) {
                for plane in &mut planes {
                    plane[i] = (f32::from(plane[i]) * (1.0 - d)) as u16;
                }
                ir[i] = (f32::from(ir[i]) * (1.0 - d)) as u16;
            }
        }
        let dirty = planes[0].clone();
        let settings = settings(Model::Ls5000, Quality::Normal, Film::Positive);

        let cal = calibrate(
            &Prescan {
                red: &planes[0],
                ir: &ir,
                rows: ROWS,
                cols,
            },
            &settings,
        )
        .expect("clear film");
        let before = planes.clone();
        let mut mask = vec![false; ROWS * cols];
        let [r, g, b] = &mut planes;
        let count = clean([r, g, b], &ir, &cal, ROWS, cols, &settings, Some(&mut mask));
        assert_eq!(mask.iter().filter(|&&m| m).count(), count);
        for (after, before) in planes.iter().zip(&before) {
            for ((after, before), masked) in after.iter().zip(before).zip(&mask) {
                assert!(after == before || *masked, "a change outside the mask");
            }
        }

        (0..depths.len())
            .map(|n| {
                let (mut lost, mut back) = (0.0, 0.0);
                for y in 10..ROWS - 10 {
                    for x in n * PITCH + 50..n * PITCH + 53 {
                        let i = y * cols + x;
                        lost += f64::from(truth[0][i]) - f64::from(dirty[i]);
                        back += f64::from(planes[0][i]) - f64::from(dirty[i]);
                    }
                }
                back / lost
            })
            .collect()
    }

    /// The batches of one thread end inside the frame, and those of 8 threads do not
    #[test]
    fn the_batches_do_not_change_the_result() {
        let on = |threads| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
            pool.expect("a pool").install(|| recovered(&[0.03, 0.30]))
        };
        assert_eq!(on(1), on(8));
    }

    /// A scratch that takes 3% off the infrared is rebuilt, with the infrared
    /// metered to 85% as the host meter does. Before, the gate moved with the
    /// metering target and let through anything under about 17%
    #[test]
    fn shallow_scratches_are_rebuilt() {
        let depths = [0.03, 0.05, 0.10, 0.30];
        for (depth, back) in depths.into_iter().zip(recovered(&depths)) {
            assert!(
                back > 0.9,
                "a {depth} scratch got {back:.2} of its light back"
            );
        }
    }
}
