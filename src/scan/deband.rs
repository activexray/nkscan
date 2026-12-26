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
    dust::integer,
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

/// Histogram cells for each unit of error. A cell is much smaller than the grain
const CELLS_PER_UNIT: f32 = 8192.0;

/// Cells in one histogram, for errors to 0.125. The end cells also count the larger errors
const CELLS: usize = 2048;

/// Cells for one CCD row: a histogram for each bin, then one cell for the groups that we do not measure
const HISTOGRAMS: usize = BINS * CELLS + 1;

/// The cell of a zero error
const ZERO: usize = CELLS / 2;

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
    /// The mean difference between the highest and the lowest row, over the measured groups
    ///
    /// The largest difference is usually in the film border, which has few groups
    typical: f32,
}

impl Steps {
    /// Measure `plane`, which has `cols` columns in groups of `gap` for each of `rows` CCD rows
    fn measure(plane: &[u16], cols: usize, gap: usize, rows: usize) -> Self {
        let lines = plane.len() / cols;
        let step = lines.div_ceil(MEASURED_PIXELS).max(1);
        // One set of histograms for each thread is sufficient
        let per_thread = lines.div_ceil(step).div_ceil(rayon::current_num_threads());
        // Changes a difference to the other rows into a difference to the mean of all rows
        let share = (rows - 1) as f32 / rows as f32;

        let counts = plane
            .par_chunks_exact(cols)
            .step_by(step)
            .with_min_len(per_thread)
            .fold(
                || {
                    (
                        vec![0u32; rows * HISTOGRAMS],
                        vec![0.0; cols / gap],
                        vec![0; cols / gap],
                    )
                },
                |(mut counts, mut groups, mut cells), line| {
                    average(line, gap, &mut groups);
                    find_cells(&groups, share, &mut cells);
                    // The first cell is for the second group
                    for (n, &cell) in cells[..groups.len().saturating_sub(2)].iter().enumerate() {
                        counts[(n + 1) % rows * HISTOGRAMS + cell as usize] += 1;
                    }
                    (counts, groups, cells)
                },
            )
            .map(|(counts, ..)| counts)
            .reduce_with(|mut a, b| {
                a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
                a
            })
            .unwrap_or_else(|| vec![0; rows * HISTOGRAMS]);

        let (mut total, mut groups) = (0.0, 0.0);
        let fits = (0..BINS)
            .filter_map(|n| {
                let bins = counts.as_chunks::<HISTOGRAMS>().0.iter();
                let bins = bins.map(|row| &row[n * CELLS..][..CELLS]);
                let mut errors = bins
                    .clone()
                    .map(robust_mean)
                    .collect::<Option<Vec<f32>>>()?;
                // What all rows have in common is the picture
                let mean = errors.iter().sum::<f32>() / rows as f32;
                errors.iter_mut().for_each(|e| *e -= mean);
                let weight = bins.flatten().map(|&n| f64::from(n)).sum::<f64>();
                total += weight * f64::from(spread(&errors));
                groups += weight;
                Some((n as f32 + 0.5, errors))
            })
            .collect();
        let typical = if groups > 0.0 { total / groups } else { 0.0 } as f32;
        Self { fits, typical }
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

    /// Fill `table` with the corrected value of every sample of `row`
    fn fill(&self, row: usize, table: &mut [u16]) {
        table.par_iter_mut().enumerate().for_each(|(v, out)| {
            *out = match v as u16 {
                // A clipped sample has no level to correct
                u16::MAX => u16::MAX,
                v => (f32::from(v) / (1.0 + self.at(row, f32::from(v)))).round() as u16,
            };
        });
    }
}

/// The difference between the highest and the lowest of `errors`
fn spread(errors: &[f32]) -> f32 {
    errors.iter().copied().fold(f32::MIN, f32::max)
        - errors.iter().copied().fold(f32::MAX, f32::min)
}

/// The darkest level to measure
const DARKEST: f32 = (1u32 << FIRST_OCTAVE as u32) as f32;

/// [`bin`] of a level from [`DARKEST`] up, rounded down. It reads the bits of the float, so a loop of it vectorizes
#[inline(always)]
fn half_octave(level: f32) -> u32 {
    const FRACTION: u32 = f32::MANTISSA_DIGITS - 1;
    const MASK: u32 = (1 << FRACTION) - 1;
    let bits = level.to_bits();
    let octave = (bits >> FRACTION).wrapping_sub(DARKEST.to_bits() >> FRACTION);
    let upper = bits & MASK >= std::f32::consts::SQRT_2.to_bits() & MASK;
    octave
        .wrapping_mul(BINS_PER_OCTAVE as u32)
        .wrapping_add(u32::from(upper))
}

/// The mean of each `gap` samples of `line`
fn average(line: &[u16], gap: usize, groups: &mut [f32]) {
    let scale = 1.0 / gap as f32;
    for (group, mean) in line.chunks_exact(gap).zip(groups) {
        *mean = group.iter().map(|&v| u32::from(v)).sum::<u32>() as f32 * scale;
    }
}

/// The histogram cell of each group that has two neighbors, in the order of the level bins
///
/// A group that we do not measure gets the cell after the last bin
fn find_cells(groups: &[f32], share: f32, cells: &mut [u32]) {
    let (Some(middle), Some(after)) = (groups.get(1..), groups.get(2..)) else {
        return;
    };
    for (((&a, &b), &c), cell) in groups.iter().zip(middle).zip(after).zip(cells) {
        let level = (a + b + c) / 3.0;
        let error = (b - (a + c) / 2.0) * share / level;
        let at = (error * CELLS_PER_UNIT + ZERO as f32 + 0.5).clamp(0.0, (CELLS - 1) as f32);
        let measured = (level >= DARKEST) & ((a - c).abs() < EDGE * level);
        let found = half_octave(level)
            .wrapping_mul(CELLS as u32)
            .wrapping_add(integer(at));
        *cell = if measured {
            found
        } else {
            HISTOGRAMS as u32 - 1
        };
    }
}

/// The mean of a histogram of errors without outliers, or `None` if it is not sufficiently accurate
fn robust_mean(counts: &[u32]) -> Option<f32> {
    let total: usize = counts.iter().map(|&n| n as usize).sum();
    let mut below = 0;
    let median = counts.iter().position(|&n| {
        below += n as usize;
        below > total / 2
    })?;
    let count = |cell: Option<usize>| cell.and_then(|c| counts.get(c)).map_or(0, |&n| n as usize);
    let mut near = count(Some(median));
    let mut spread = 0;
    while near <= total / 2 {
        spread += 1;
        near += count(median.checked_sub(spread)) + count(median.checked_add(spread));
    }
    let sigma = DEVIATION * spread as f32;

    let reach = (OUTLIER * sigma) as usize;
    let first = median.saturating_sub(reach);
    let (sum, n) = counts[first..=(median + reach).min(CELLS - 1)]
        .iter()
        .zip(first..)
        .fold((0.0f64, 0usize), |(sum, n), (&count, cell)| {
            let error = cell as f64 - ZERO as f64;
            (sum + error * f64::from(count), n + count as usize)
        });
    let accuracy = sigma / CELLS_PER_UNIT / (n as f32).sqrt();
    (n >= FEWEST && accuracy < TOLERANCE).then_some((sum / n as f64) as f32 / CELLS_PER_UNIT)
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

    let mut tables = vec![vec![0; LEVELS]; rows];
    for (channel, plane) in layout.colors().zip(&mut samples.colors) {
        let steps = Steps::measure(plane, pass.cols, gap, rows);
        debug!(channel, ?steps, "CCD row steps");
        info!(
            channel,
            "removing bands of {:.2}% on average",
            steps.typical * 100.0
        );
        for (row, table) in tables.iter_mut().enumerate() {
            steps.fill(row, table);
        }
        plane.par_chunks_exact_mut(pass.cols).for_each(|line| {
            for (group, table) in line.chunks_mut(gap).zip(tables.iter().cycle()) {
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
        assert!(Steps::measure(&banded, COLS, GAP, 3).typical > 0.011);

        let clean = run(banded, (3, GAP), ColorInterleaving::MULTILINE_SIMULTANEOUS);
        assert!(Steps::measure(&clean, COLS, GAP, 3).typical < 0.001);
    }

    /// The LS-5000 has 2 rows, one column apart at full resolution
    #[test]
    fn the_step_between_two_rows_is_removed() {
        let banded = plane(&[0.004, -0.004], 1);
        assert!(Steps::measure(&banded, COLS, 1, 2).typical > 0.007);

        let clean = run(banded, (2, 1), ColorInterleaving::MULTILINE_SIMULTANEOUS);
        assert!(Steps::measure(&clean, COLS, 1, 2).typical < 0.001);
    }

    /// The film border is dark, small, and has a larger step than the picture
    #[test]
    fn a_dark_border_does_not_set_the_typical_step() {
        let border = 20 * COLS;
        let mut banded = plane(&[0.001, 0.0, -0.001], GAP);
        for (v, b) in banded[..border]
            .iter_mut()
            .zip(plane(&[0.01, 0.0, -0.01], GAP))
        {
            *v = b / 8;
        }
        let steps = Steps::measure(&banded, COLS, GAP, 3);
        assert!(spread(&steps.fits[0].1) > 0.015);
        assert!((0.001..0.004).contains(&steps.typical), "{}", steps.typical);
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
    fn the_bits_of_a_level_give_its_bin() {
        for v in DARKEST as u16..=u16::MAX {
            let level = f32::from(v);
            assert_eq!(Some(half_octave(level) as f32), bin(level).map(f32::floor));
        }
    }

    #[test]
    fn a_clipped_sample_stays_clipped() {
        let steps = Steps {
            fits: vec![(4.5, vec![0.01, 0.0, -0.01])],
            typical: 0.02,
        };
        for row in 0..3 {
            let mut table = vec![0; LEVELS];
            steps.fill(row, &mut table);
            assert_eq!(table[LEVELS - 1], u16::MAX);
        }
    }

    #[test]
    fn a_plane_with_no_lines_has_no_steps() {
        assert!(Steps::measure(&[], COLS, GAP, 3).fits.is_empty());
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
