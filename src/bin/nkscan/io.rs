//! Writing a finished pass out as 16-bit TIFF
//!
//! One file for the color planes and, where the pass carried infrared, one
//! beside it for that. Infrared is not a color and a fourth sample would be
//! read as alpha, so it does not share a file.
//!
//! Uncompressed: the samples are film grain, which deflates poorly, and the
//! write is hundreds of megabytes either way.

use crate::mono::{self, Luminance};
use anyhow::{Context, Result, bail};
use nkscan::{
    protocol::{
        decode::{Samples, filled_columns},
        window::Channel,
    },
    scan::pass::Pass,
};
use std::{
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
};
use tiff::{
    encoder::{
        Rational, TiffEncoder,
        colortype::{ColorType, Gray16, RGB16},
    },
    tags::{ResolutionUnit, Tag},
};
use tracing::{debug, warn};

/// What a frame's files are named, one-indexed, infrared beside the color
pub fn paths(basename: &Path, n: usize) -> (PathBuf, PathBuf) {
    let stem = basename.display();
    (
        PathBuf::from(format!("{stem}_{n}.tiff")),
        PathBuf::from(format!("{stem}_{n}_IR.tiff")),
    )
}

/// What a strip's thumbnail is named, numbered by the strip's first frame
pub fn thumbnail_path(basename: &Path, n: usize) -> PathBuf {
    PathBuf::from(format!("{}_{n}_thumbnail.tiff", basename.display()))
}

/// The first frame number at or after `from` whose files are all free
///
/// A deleted frame leaves a gap, and the scan that replaces it fills that gap.
/// Asked again for each frame, so a strip longer than the gap skips the files
/// after it. The infrared file counts, so a pair always shares one number. The
/// thumbnail counts too: a strip with no frames on it still takes a number
pub fn next_free(basename: &Path, from: usize) -> usize {
    (from..)
        .find(|&n| {
            let (color, ir) = paths(basename, n);
            !color.exists() && !ir.exists() && !thumbnail_path(basename, n).exists()
        })
        .expect("the range is unbounded")
}

/// Write one frame, returning the files it made
///
/// `icc` is embedded as-is where it is given. Without one the file says nothing
/// about its color, which is the truth: the samples are linear and this unit
/// has no characterization of its own.
///
/// `mono` writes one gray plane rather than three color ones. The pass is a
/// color one either way, since the unit scans RGB whatever the film is, so the
/// three become one the way Nikon's driver does it: through the monochrome
/// profile to XYZ, keeping Y. That is what `icc` is for on a mono write, and
/// the file is tagged with a gray space instead. Without a profile to convert
/// through there is nothing to weight the channels by, so it keeps green.
///
/// `infrared` says whether to keep the mask. Cleaning takes the IR pass for
/// itself, so a pass can carry infrared the operator never asked to see.
pub fn write_frame(
    basename: &Path,
    n: usize,
    samples: &Samples,
    pass: &Pass,
    icc: Option<&[u8]>,
    mono: bool,
    infrared: bool,
) -> Result<Vec<PathBuf>> {
    let plane = |channel: Channel| plane_of(pass, channel);
    let color = color_planes(pass);

    let (color_path, ir_path) = paths(basename, n);
    let mut written = Vec::new();
    let planes: Vec<&[u16]> = samples.colors.iter().map(Vec::as_slice).collect();

    // Three channels and a profile to weigh them by is the only way to make
    // luminance. Anything less falls back to the channel 2-11-3 calls the
    // default, which is green
    let luminance = match (mono, color.len(), icc) {
        (true, 3, Some(icc)) => Some(Luminance::from_profile(icc)?),
        (true, _, _) => {
            warn!("no monochrome profile for this unit, so the gray is the green channel alone");
            None
        }
        (false, _, _) => None,
    };
    let fallback = mono
        .then(|| plane(Channel::Green).or_else(|| plane(Channel::Default)))
        .flatten();

    match (&luminance, fallback, color.len()) {
        (Some(luminance), _, _) => {
            let gray = mono::gray_profile()?;
            let source_planes = [color[0], color[1], color[2]];
            write_planes::<Gray16>(
                &color_path,
                &planes,
                pass,
                Source::Luminance {
                    planes: source_planes,
                    luminance,
                },
                Some(&gray),
            )?
        }
        (None, Some(gray), _) => {
            write_planes::<Gray16>(&color_path, &planes, pass, Source::Planes(&[gray]), None)?
        }
        (None, None, 3) => {
            write_planes::<RGB16>(&color_path, &planes, pass, Source::Planes(&color), icc)?
        }
        (None, None, 1) => {
            write_planes::<Gray16>(&color_path, &planes, pass, Source::Planes(&color), icc)?
        }
        (None, None, n) => bail!("{n} color planes is not a TIFF this writes"),
    }
    written.push(color_path);

    if let Some(ir) = samples.ir.as_ref().filter(|_| infrared) {
        // The mask measures obstructions rather than color, so no profile
        write_planes::<Gray16>(&ir_path, &[ir], pass, Source::Planes(&[0]), None)?;
        written.push(ir_path);
    }

    Ok(written)
}

/// Where `channel` sits in the color buffer, which carries only the color
/// channels of `pass.layout.channels`, in the same relative order
fn plane_of(pass: &Pass, channel: Channel) -> Option<usize> {
    pass.layout
        .colors()
        .position(|id| Channel::from(id) == channel)
}

/// R, G, B whatever order the stream interleaves them in
///
/// A unit that scans one channel calls it the default rather than green
fn color_planes(pass: &Pass) -> Vec<usize> {
    let color: Vec<usize> = [Channel::Red, Channel::Green, Channel::Blue]
        .into_iter()
        .filter_map(|c| plane_of(pass, c))
        .collect();
    match color.is_empty() {
        true => plane_of(pass, Channel::Default).into_iter().collect(),
        false => color,
    }
}

/// Write a strip's framing thumbnail, returning the file it made
///
/// This is the pass frame detection reads, kept as it arrived: no profile and
/// no monochrome conversion, since what it is for is measuring the detector
/// against, not looking at. The samples are stretched to full scale here
/// rather than in the caller's buffer, which detection still has to read
pub fn write_thumbnail(
    basename: &Path,
    n: usize,
    samples: &Samples,
    pass: &Pass,
) -> Result<PathBuf> {
    let color = color_planes(pass);

    let mut samples = samples.clone();
    samples.to_full_scale(pass.layout.sample_bits());
    let planes: Vec<&[u16]> = samples.colors.iter().map(Vec::as_slice).collect();

    let path = thumbnail_path(basename, n);
    match color.len() {
        3 => write_planes::<RGB16>(&path, &planes, pass, Source::Planes(&color), None)?,
        1 => write_planes::<Gray16>(&path, &planes, pass, Source::Planes(&color), None)?,
        n => bail!("{n} color planes is not a thumbnail this writes"),
    }
    Ok(path)
}

/// Where a file's samples come from
enum Source<'a> {
    /// These channels of the pass, as they are
    Planes(&'a [usize]),
    /// One value weighed out of three channels, which is what a gray file of a
    /// color pass is
    Luminance {
        planes: [usize; 3],
        luminance: &'a Luminance,
    },
}

impl Source<'_> {
    /// Samples this puts in the file for each pixel
    fn per_pixel(&self) -> usize {
        match self {
            Source::Planes(planes) => planes.len(),
            Source::Luminance { .. } => 1,
        }
    }
}

/// Write `source` to one file, a strip at a time
///
/// `planes` is one slice per channel, never interleaved; a TIFF holds only
/// what is going in this file, so each strip is gathered rather than copied
fn write_planes<C>(
    path: &Path,
    planes: &[&[u16]],
    pass: &Pass,
    source: Source<'_>,
    icc: Option<&[u8]>,
) -> Result<()>
where
    C: ColorType<Inner = u16>,
{
    let file = BufWriter::new(
        File::create_new(path).with_context(|| format!("creating {}", path.display()))?,
    );
    let mut tiff = TiffEncoder::new(file)?;
    // Only what arrived. The tail of a short pass is padding, not film
    let (cols, stride) = (filled_columns(planes, pass.rows, pass.cols), pass.cols);
    let mut image = tiff.new_image::<C>(cols as u32, pass.rows as u32)?;

    // 2-10 resolves both axes to the same pitch for a scan, so one number
    image.resolution(
        ResolutionUnit::Inch,
        Rational {
            n: pass.layout.dpi,
            d: 1,
        },
    );
    if let Some(icc) = icc {
        image.encoder().write_tag(Tag::IccProfile, icc)?;
    }

    // Already full scale: `to_full_scale` stretched the buffer after the pass
    let at = |pixel: usize, plane: usize| planes[plane][(pixel / cols) * stride + pixel % cols];

    let per_pixel = source.per_pixel();
    let mut strip = Vec::new();
    let mut done = 0usize;
    while image.next_strip_sample_count() > 0 {
        let count = image.next_strip_sample_count() as usize;
        let pixels = count / per_pixel;
        let first = done / per_pixel;

        strip.clear();
        strip.reserve(count);
        for pixel in first..first + pixels {
            match &source {
                Source::Planes(planes) => strip.extend(planes.iter().map(|&p| at(pixel, p))),
                Source::Luminance { planes, luminance } => strip.push(luminance.of([
                    at(pixel, planes[0]),
                    at(pixel, planes[1]),
                    at(pixel, planes[2]),
                ])),
            }
        }
        image.write_strip(&strip)?;
        done += count;
    }
    image.finish()?;

    debug!(path = %path.display(), samples = per_pixel, "wrote");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nkscan::protocol::image::Layout;
    use tiff::decoder::{Decoder, DecodingResult};

    #[test]
    fn numbering_fills_gaps_and_skips_files() {
        let dir = std::env::temp_dir().join(format!("nkscan-numbers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory to write into");
        let basename = dir.join("roll");
        for name in ["roll_1.tiff", "roll_3_IR.tiff", "roll_4_thumbnail.tiff"] {
            File::create(dir.join(name)).expect("a file");
        }
        assert_eq!(next_free(&basename, 1), 2);
        assert_eq!(next_free(&basename, 3), 5);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The unit pads a pass that runs out of film rather than truncating it,
    /// so the pass reports complete and its tail is zeros. Writing that out
    /// would put a black band on the end of every file
    #[test]
    fn a_padded_pass_writes_only_the_columns_that_hold_film() {
        let (rows, promised, filled) = (4usize, 8usize, 5usize);
        let layout = Layout::single_line(rows as u32, promised as u32, vec![1, 2, 3]);
        // Each sample says which column it came from, so the gather is checked
        // and not just the width
        let plane: Vec<u16> = (0..rows * promised)
            .map(|i| match i % promised < filled {
                true => (i % promised) as u16 + 1,
                false => 0,
            })
            .collect();
        let samples = Samples {
            colors: vec![plane; 3],
            ir: None,
        };
        let pass = Pass {
            layout,
            cooperation: Vec::new(),
            complete: true,
            blocks: promised,
            rows,
            cols: promised,
        };

        let dir = std::env::temp_dir().join(format!("nkscan-io-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory to write into");
        let path = write_thumbnail(&dir.join("t"), 0, &samples, &pass).expect("a thumbnail");

        // A file that exists is never replaced
        assert!(write_thumbnail(&dir.join("t"), 0, &samples, &pass).is_err());

        let mut decoder = Decoder::new(std::io::BufReader::new(
            File::open(&path).expect("the file it just wrote"),
        ))
        .expect("a TIFF");
        assert_eq!(
            decoder.dimensions().expect("dimensions"),
            (filled as u32, rows as u32)
        );

        let DecodingResult::U16(read) = decoder.read_image().expect("samples") else {
            panic!("not 16-bit samples")
        };
        // Every row is columns 1..=filled and none of the tail. The samples
        // are already 16 bits, so `to_full_scale` leaves them alone
        let want: Vec<u16> = (0..rows)
            .flat_map(|_| (1..=filled as u16).flat_map(|x| [x; 3]))
            .collect();
        assert_eq!(read, want);
        std::fs::remove_dir_all(&dir).ok();
    }
}
