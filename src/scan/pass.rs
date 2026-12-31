//! Taking one scan pass over the film
//!
//! Every kind of pass, thumbnail, prescan and scan alike, is the same four
//! commands. The I/O lives on [`Session`](crate::session::Session); this module holds the pure types
//! and the decoder builder.

use crate::{
    error::Error,
    protocol::{
        caps::set_window::ColorInterleaving,
        curves::Curves,
        data::CooperativeAction,
        decode::{Image, Samples, filled_columns},
        image::Layout,
    },
};

/// A finished scan pass
///
/// The samples are the caller's buffer, so this struct carries only what describes them
#[derive(Debug, Clone)]
pub struct Pass {
    /// The stream's shape, as far as 2-10's formula describes it
    pub layout: Layout,
    /// What the unit asked the host to do with the data, if anything
    pub cooperation: Vec<CooperativeAction>,
    /// Whether every block the layout promised arrived
    pub complete: bool,
    /// How many of them did. A pass can come back short, and one that comes
    /// back with none is a pass the unit gave nothing for
    pub blocks: usize,
    /// Image rows and columns: the sensor (the layout's pixels) and the feed
    /// (its lines)
    pub rows: usize,
    pub cols: usize,
}

impl Pass {
    /// The image this pass filled
    ///
    /// The tail of a short pass is padding, and zeros read flatter down the
    /// sensor than film does. Anything that measures the pass has to stop
    /// where the data stops
    pub fn image<'a>(&self, samples: &'a Samples) -> Result<Image<'a>, Error> {
        let planes: Vec<&[u16]> = samples.colors.iter().map(Vec::as_slice).collect();
        let cols = filled_columns(&planes, self.rows, self.cols);
        Image::partial(&self.layout, samples, cols)
    }

    /// Keep only the feed columns `columns`, in that order, in `samples` and in this pass
    pub fn keep_columns(&mut self, samples: &mut Samples, columns: &[usize]) {
        let (rows, stride) = (self.rows, self.cols);
        let gather = |plane: &mut Vec<u16>| {
            *plane = (0..rows)
                .flat_map(|y| columns.iter().map(move |&x| (y, x)))
                .map(|(y, x)| plane[y * stride + x])
                .collect();
        };
        samples.colors.iter_mut().for_each(gather);
        if let Some(ir) = samples.ir.as_mut().filter(|ir| !ir.is_empty()) {
            gather(ir);
        }
        self.cols = columns.len();
        self.layout.lines = columns.len() as u32;
    }
}

/// How far along a pass is, reported once per chunk
///
/// `total` is the layout's own arithmetic and the cooperative modes can make it
/// wrong, so a pass can finish short of it or run past. [`Pass::complete`] is
/// what answers whether everything arrived
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Bytes taken off the unit so far
    pub bytes: u64,
    /// Bytes the layout says the pass holds
    pub total: u64,
    /// Blocks the decoder has unscrambled
    pub blocks: usize,
    /// Feed columns the decoder has written into the samples so far
    ///
    /// The samples are filled left to right, so this is how much of the image
    /// is real and how much is still as the buffer was allocated
    pub columns: usize,
    /// Image rows and columns of the pass being read: the sensor and the feed
    pub rows: usize,
    pub cols: usize,
}

/// The columns a live callback has not been given yet
///
/// `seen` is the column count the previous call was given, and is left at
/// `last`. `columns` is clipped to `cols`, because a short pass can report more
/// columns than the layout holds. `None` when there is nothing new
pub fn live_columns(seen: &mut usize, columns: usize, cols: usize) -> Option<(usize, usize)> {
    let last = columns.min(cols);
    if last <= *seen {
        return None;
    }
    let first = *seen;
    *seen = last;
    Some((first, last))
}

/// Copy the columns `first..last` of every row of one plane into a band
///
/// The band is `(rows, last - first)` row-major, the shape the live callback is
/// given for each color channel
pub fn band(plane: &[u16], rows: usize, cols: usize, first: usize, last: usize) -> Vec<u16> {
    let width = last - first;
    let mut out = Vec::with_capacity(rows * width);
    for y in 0..rows {
        out.extend_from_slice(&plane[y * cols + first..y * cols + last]);
    }
    out
}

/// Build a decoder for a scan pass, applying CCD correction only for multi-line
pub fn decoder<'a>(
    layout: &Layout,
    curves: Option<&'a Curves>,
) -> Result<crate::protocol::decode::Decoder<'a>, Error> {
    let decoder = crate::protocol::decode::Decoder::new(layout)?;
    match curves.filter(|_| {
        layout
            .interleaving
            .contains(ColorInterleaving::MULTILINE_SIMULTANEOUS)
    }) {
        Some(curves) => Ok(decoder.correcting(curves)),
        None => Ok(decoder),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_columns_advances_once_per_new_block() {
        let mut seen = 0;
        // two blocks, then a repeat, then the rest, then more than the pass holds
        assert_eq!(live_columns(&mut seen, 100, 240), Some((0, 100)));
        assert_eq!(live_columns(&mut seen, 200, 240), Some((100, 200)));
        assert_eq!(live_columns(&mut seen, 200, 240), None);
        assert_eq!(live_columns(&mut seen, 240, 240), Some((200, 240)));
        assert_eq!(live_columns(&mut seen, 300, 240), None);
        assert_eq!(seen, 240);
    }

    #[test]
    fn live_columns_clips_to_the_pass_width() {
        let mut seen = 0;
        assert_eq!(live_columns(&mut seen, 500, 240), Some((0, 240)));
        assert_eq!(seen, 240);
    }

    #[test]
    fn a_band_holds_the_new_columns_of_every_row() {
        // 3 rows, 5 columns, row-major: value = y * 10 + x
        let plane: Vec<u16> = (0..3)
            .flat_map(|y| (0..5).map(move |x| y * 10 + x))
            .collect();
        assert_eq!(band(&plane, 3, 5, 2, 4), vec![2, 3, 12, 13, 22, 23]);
        // the whole plane through one call is the plane itself
        assert_eq!(band(&plane, 3, 5, 0, 5), plane);
    }
}
