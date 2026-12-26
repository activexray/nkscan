//! Remove the bands that the CCD rows leave in a multi-line pass
//!
//! A multi-line pass reads the film with 2 or 3 CCD rows. Each row gives `gap`
//! adjacent output columns, then the next row gives the next `gap` columns. The
//! rows do not respond the same, so the image has a step at each `gap` columns.
//! [`Curves`](crate::protocol::curves::Curves) removes most of the step. This
//! measures the remainder in the image and removes it.
//!
//! The picture is not periodic at the row spacing, so its effect averages out
//! over the full frame. The step does not average out.

use crate::{
    protocol::{caps::set_window::ColorInterleaving, decode::Samples},
    scan::pass::Pass,
};
use rayon::prelude::*;
use tracing::*;

/// Samples a lookup table covers
const LEVELS: usize = u16::MAX as usize + 1;

/// Fits for each octave. On an LS-9000, one gain and one offset leave 0.3% of the level
const BINS_PER_OCTAVE: f32 = 2.0;

/// The darkest level to measure, as a power of 2. The curves say nothing near the dark offset
const FIRST_OCTAVE: f32 = 8.0;

/// Fits from the darkest level to full scale
const BINS: usize = ((16.0 - FIRST_OCTAVE) * BINS_PER_OCTAVE) as usize;

/// A larger change across three groups is an edge in the picture. The LS-9000 rows differ by less than 0.02
const EDGE: f32 = 0.05;

/// The largest standard error of a fit that we use. Grain hides a step this small
const TOLERANCE: f32 = 2e-4;

/// Sensor pixels to measure, half of an LS-9000 line. The other half gives the same fit
const MEASURED_PIXELS: usize = 4500;

/// The fewest samples in a fit. A small number can agree by chance
const FEWEST: usize = 100;

/// Standard deviations from the median to an outlier, the usual limit
const OUTLIER: f32 = 3.0;

/// The standard deviation of a normal distribution, over its median absolute deviation
const DEVIATION: f32 = 1.4826;

/// The bin of `level`, not rounded. `None` below the darkest level to measure
fn bin(level: f32) -> Option<f32> {
    let at = (level.log2() - FIRST_OCTAVE) * BINS_PER_OCTAVE;
    (at >= 0.0).then_some(at)
}

/// The error of each CCD row against the mean of the rows, as a fraction of the level
#[derive(Debug, Clone, PartialEq)]
struct Steps {
    /// The bin center and the error of each row, darkest first
    fits: Vec<(f32, Vec<f32>)>,
}

impl Steps {
    /// Measure `plane`, which has `cols` columns in groups of `gap` for each of `rows` CCD rows
    fn measure(plane: &[u16], cols: usize, gap: usize, rows: usize) -> Self {
        let step = (plane.len() / cols).div_ceil(MEASURED_PIXELS).max(1);
        // Changes a difference to the other rows into a difference to the mean of all rows
        let share = (rows - 1) as f32 / rows as f32;

        let mut bins = plane
            .par_chunks_exact(cols)
            .step_by(step)
            .fold(
                || vec![Vec::new(); BINS * rows],
                |mut bins, line| {
                    let groups: Vec<f32> = line
                        .chunks_exact(gap)
                        .map(|g| g.iter().map(|&v| f32::from(v)).sum::<f32>() / gap as f32)
                        .collect();
                    for (n, w) in groups.windows(3).enumerate() {
                        let level = (w[0] + w[1] + w[2]) / 3.0;
                        let Some(at) = bin(level) else { continue };
                        if (w[0] - w[2]).abs() < EDGE * level {
                            let error = (w[1] - (w[0] + w[2]) / 2.0) * share / level;
                            bins[(at as usize).min(BINS - 1) * rows + (n + 1) % rows].push(error);
                        }
                    }
                    bins
                },
            )
            .reduce(
                || vec![Vec::new(); BINS * rows],
                |mut a, b| {
                    a.iter_mut().zip(b).for_each(|(a, b)| a.extend(b));
                    a
                },
            );

        let fits = bins
            .chunks_exact_mut(rows)
            .enumerate()
            .filter_map(|(n, bin)| {
                let mut errors = bin
                    .iter_mut()
                    .map(|errors| robust_mean(errors))
                    .collect::<Option<Vec<f32>>>()?;
                // What all rows have in common is the picture
                let mean = errors.iter().sum::<f32>() / rows as f32;
                errors.iter_mut().for_each(|e| *e -= mean);
                Some((n as f32 + 0.5, errors))
            })
            .collect();
        Self { fits }
    }

    /// The error of `row` at `level`. The end fits continue past the measured levels
    fn at(&self, row: usize, level: f32) -> f32 {
        let at = bin(level).unwrap_or(0.0);
        let after = self.fits.partition_point(|(center, _)| *center < at);
        let (Some((hi, b)), Some((lo, a))) = (
            self.fits.get(after).or(self.fits.last()),
            self.fits.get(after.saturating_sub(1)),
        ) else {
            return 0.0;
        };
        match hi - lo {
            0.0 => b[row],
            span => a[row] + (b[row] - a[row]) * (at - lo) / span,
        }
    }

    /// The corrected value of every sample of `row`
    fn table(&self, row: usize) -> Vec<u16> {
        (0..LEVELS)
            .map(|v| match v as u16 {
                // A clipped sample has no level to correct
                u16::MAX => u16::MAX,
                v => (f32::from(v) / (1.0 + self.at(row, f32::from(v)))).round() as u16,
            })
            .collect()
    }

    /// The largest difference between two rows
    fn largest(&self) -> f32 {
        self.fits
            .iter()
            .map(|(_, e)| {
                e.iter().copied().fold(f32::MIN, f32::max)
                    - e.iter().copied().fold(f32::MAX, f32::min)
            })
            .fold(0.0, f32::max)
    }
}

/// The mean of `values` without outliers, or `None` if it is not sufficiently accurate
fn robust_mean(values: &mut [f32]) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    let middle = values.len() / 2;
    let median = *values.select_nth_unstable_by(middle, f32::total_cmp).1;
    let mut spread: Vec<f32> = values.iter().map(|v| (v - median).abs()).collect();
    let sigma = DEVIATION * *spread.select_nth_unstable_by(middle, f32::total_cmp).1;

    let (sum, n) = values
        .iter()
        .filter(|v| (*v - median).abs() <= OUTLIER * sigma)
        .fold((0.0f64, 0usize), |(sum, n), v| (sum + f64::from(*v), n + 1));
    (n >= FEWEST && sigma / (n as f32).sqrt() < TOLERANCE).then_some((sum / n as f64) as f32)
}

/// Remove the bands from the color planes of `pass`, in place
///
/// The samples must be at full scale. A single-line pass has no bands and does not change
pub fn deband(samples: &mut Samples, pass: &Pass) {
    let layout = &pass.layout;
    let (rows, gap) = (
        usize::from(layout.ccd_lines),
        layout.registration_gap as usize,
    );
    if !layout
        .interleaving
        .contains(ColorInterleaving::MULTILINE_SIMULTANEOUS)
        || !matches!(rows, 2 | 3)
        || gap == 0
    {
        return;
    }

    for (channel, plane) in layout.colors().zip(&mut samples.colors) {
        let steps = Steps::measure(plane, pass.cols, gap, rows);
        debug!(channel, ?steps, "CCD row steps");
        info!(
            channel,
            "removing bands of up to {:.2}%",
            steps.largest() * 100.0
        );
        let tables = Vec::from_fn(rows, |row| steps.table(row));
        plane.par_chunks_exact_mut(pass.cols).for_each(|line| {
            for (n, group) in line.chunks_mut(gap).enumerate() {
                let table = &tables[n % rows];
                for v in group {
                    *v = table[usize::from(*v)];
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLS: usize = 36 * 40;
    /// The LS-9000 row spacing at full resolution
    const GAP: usize = 12;

    /// A brightness ramp with grain, and `error` of the level added to each CCD row
    fn plane(error: &[f32], gap: usize) -> Vec<u16> {
        let mut seed = 1u32;
        Vec::from_fn(600 * COLS, |i| {
            let (y, x) = (i / COLS, i % COLS);
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = (seed >> 16) as f32 / 65536.0 - 0.5;
            let level = 4000.0 + 40.0 * y as f32 + 3.0 * x as f32;
            (level * (1.0 + 0.04 * grain) * (1.0 + error[x / gap % error.len()])).round() as u16
        })
    }

    fn pass(rows: usize, ccd: (u8, usize), interleaving: ColorInterleaving) -> Pass {
        let (ccd_lines, gap) = ccd;
        let mut layout =
            crate::protocol::image::Layout::single_line(rows as u32, COLS as u32, vec![1]);
        layout.interleaving = interleaving;
        layout.ccd_lines = ccd_lines;
        layout.registration_gap = gap as u32;
        Pass {
            layout,
            cooperation: vec![],
            complete: true,
            blocks: COLS / (usize::from(ccd_lines) * gap),
            rows,
            cols: COLS,
        }
    }

    /// Deband `plane` from a sensor with `ccd` rows and row spacing
    fn run(plane: Vec<u16>, ccd: (u8, usize), interleaving: ColorInterleaving) -> Vec<u16> {
        let mut samples = Samples {
            colors: vec![plane],
            ir: None,
        };
        deband(&mut samples, &pass(600, ccd, interleaving));
        samples.colors.remove(0)
    }

    #[test]
    fn the_step_between_the_rows_is_removed() {
        let banded = plane(&[0.006, 0.0, -0.006], GAP);
        assert!(Steps::measure(&banded, COLS, GAP, 3).largest() > 0.011);

        let clean = run(banded, (3, GAP), ColorInterleaving::MULTILINE_SIMULTANEOUS);
        assert!(Steps::measure(&clean, COLS, GAP, 3).largest() < 0.001);
    }

    /// The LS-5000 has 2 rows, one column apart at full resolution
    #[test]
    fn the_step_between_two_rows_is_removed() {
        let banded = plane(&[0.004, -0.004], 1);
        assert!(Steps::measure(&banded, COLS, 1, 2).largest() > 0.007);

        let clean = run(banded, (2, 1), ColorInterleaving::MULTILINE_SIMULTANEOUS);
        assert!(Steps::measure(&clean, COLS, 1, 2).largest() < 0.001);
    }

    #[test]
    fn rows_that_agree_stay_the_same() {
        let flat = plane(&[0.0; 3], GAP);
        let out = run(
            flat.clone(),
            (3, GAP),
            ColorInterleaving::MULTILINE_SIMULTANEOUS,
        );
        for (a, b) in flat.iter().zip(&out) {
            assert!(f32::from(a.abs_diff(*b)) <= 1.0 + 0.0005 * f32::from(*a));
        }
    }

    #[test]
    fn a_single_line_pass_does_not_change() {
        let banded = plane(&[0.006, 0.0, -0.006], GAP);
        let out = run(
            banded.clone(),
            (3, GAP),
            ColorInterleaving::LINE_WITHOUT_DISTANCE,
        );
        assert_eq!(out, banded);
    }

    #[test]
    fn a_clipped_sample_stays_clipped() {
        let steps = Steps {
            fits: vec![(4.5, vec![0.01, 0.0, -0.01])],
        };
        for row in 0..3 {
            assert_eq!(steps.table(row)[LEVELS - 1], u16::MAX);
        }
    }

    #[test]
    fn a_plane_too_dark_to_measure_does_not_change() {
        let dark = vec![0u16; 600 * COLS];
        assert_eq!(
            run(
                dark.clone(),
                (3, GAP),
                ColorInterleaving::MULTILINE_SIMULTANEOUS
            ),
            dark
        );
    }
}
