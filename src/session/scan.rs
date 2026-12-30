//! Taking scan passes: thumbnail, prescan, and full resolution
//!
//! Every kind of pass is the same sequence: stage the windows, start the scan,
//! read the stream a chunk at a time while a decoder unscrambles it.

use super::Session;
use crate::time::Instant;
use crate::{
    error::Error,
    protocol::{decode::Samples, image::Layout, window::Window},
    scan::{
        meter,
        pass::{self, Pass, Progress},
        profile::Film,
    },
    session::window::Started,
};
#[cfg(not(target_arch = "wasm32"))]
use std::{
    collections::VecDeque,
    sync::mpsc::{self, Receiver, Sender},
    thread,
};
use std::{
    ops::ControlFlow,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tracing::*;

/// How many raw chunks the reader and decoder have in flight between them
#[cfg(not(target_arch = "wasm32"))]
const POOL: usize = 3;

/// A chunk handed from the reader thread to the decoder, or how the stream ended
#[cfg(not(target_arch = "wasm32"))]
enum Chunk {
    Data(Vec<u8>),
    End,
    Failed(Error),
}

/// The position in the stream at the end of the last chunk: the line, the
/// reading of that line, and the offset into that reading
struct TruncationState {
    line: usize,
    reading: u32,
    offset_in_reading: usize,
}

impl TruncationState {
    fn new() -> Self {
        Self {
            line: 0,
            reading: 0,
            offset_in_reading: 0,
        }
    }
}

fn strip_truncation(buf: &mut Vec<u8>, state: &mut TruncationState, layout: &Layout) {
    // 2-11-5-3 counts the invalid bytes per CCD row, so packed rows carry one
    // set each and the whole group is what a reading means here
    let rows = usize::from(layout.packed_rows);

    let readings = layout.readings();
    let total_lines = layout.lines as usize;
    let first_line = layout.truncated_lines_frame.0 as usize;
    let last_line = total_lines - layout.truncated_lines_frame.1 as usize;

    let mut read = 0;
    let mut write = 0;

    while read < buf.len() {
        // The unit attaches its invalid bytes to each reading of a line, so
        // each reading is stripped separately
        let reading_bytes = (layout.bytes_per_reading(state.reading) as usize * rows).max(1);
        let (first_bytes, last_bytes) = layout.truncated_bytes(state.reading);
        let (first_bytes, last_bytes) = (first_bytes as usize * rows, last_bytes as usize * rows);
        let remaining_in_reading = reading_bytes.saturating_sub(state.offset_in_reading);
        let n = remaining_in_reading.min(buf.len() - read);

        let line = state.line;

        // Is this line part of the actual image?
        if line >= first_line && line < last_line {
            let reading_start = state.offset_in_reading;
            let reading_end = state.offset_in_reading + n;

            // Keep only the intersection with:
            //
            //     [first_bytes, reading_bytes - last_bytes)
            //
            let keep_start = reading_start.max(first_bytes);
            let keep_end = reading_end.min(reading_bytes.saturating_sub(last_bytes));

            if keep_start < keep_end {
                let src_start = read + (keep_start - reading_start);
                let src_end = read + (keep_end - reading_start);
                let len = src_end - src_start;

                buf.copy_within(src_start..src_end, write);
                write += len;
            }
        }

        read += n;
        state.offset_in_reading += n;

        if state.offset_in_reading == reading_bytes {
            state.offset_in_reading = 0;
            state.reading += 1;
            if state.reading == readings {
                state.reading = 0;
                state.line += 1;
            }
        }
    }

    buf.truncate(write);
}

impl Session {
    /// Stage the windows and start a scan pass, returning once the data is ready
    ///
    /// `timeout` bounds the wait for the unit to report ready after SCAN, and
    /// nothing else. Each read of the data that follows carries its own
    /// `MOVE_TIMEOUT`, so a long pass is bounded a chunk
    /// at a time rather than as a whole.
    ///
    /// The caller owes the unit a read: a scan whose data is never read locks
    /// out every command that follows
    pub async fn start_pass(
        &mut self,
        windows: &[Window],
        timeout: Duration,
    ) -> Result<Started, Error> {
        for w in windows {
            self.set_window(w).await?;
        }
        let started = self.scan(windows).await?;
        // Whether the unit reports ready as soon as it is streaming or only
        // once the whole pass is taken decides what this budget has to cover
        let waited = Instant::now();
        self.test_unit_ready(timeout).await?;
        debug!(ready_in = ?waited.elapsed(), "scan ready");
        Ok(started)
    }

    /// Start a pass and unscramble it into `samples` as it arrives
    ///
    /// `samples` is resized for this pass's shape; the caller owns it, so a
    /// batch reuses the one allocation pass to pass rather than growing a new
    /// one. `samples.color` is row-major, channels interleaved per pixel, and
    /// `samples.ir` is likewise but only `Some` where the windows carried
    /// infrared. See [`Samples`].
    pub async fn scan_pass(
        &mut self,
        windows: &[Window],
        timeout: Duration,
        samples: &mut Samples,
    ) -> Result<Pass, Error> {
        self.scan_pass_with(windows, timeout, samples, |_, _| ControlFlow::Continue(()))
            .await
    }

    /// The same as [`Self::scan_pass`], telling `on` how far along the pass is
    /// after every chunk and letting it cancel the pass by returning `Break`
    ///
    /// `on` is also handed the samples, so it can read what has been decoded so
    /// far: [`Progress::columns`] is how many feed columns from the left are
    /// whole, and the rest of the buffer is still as it was allocated
    ///
    /// `on` runs on the decoding thread between chunks, so anything slow in it
    /// is time the unit spends waiting for the next read with its buffer filling.
    /// A cancelled pass fails with [`Error::Cancelled`]; the unread remainder is
    /// drained by [`Chunks`](super::image::Chunks)'s own `Drop`, the same path
    /// a consumer that simply stops reading already takes, so nothing here has
    /// to wait for the mechanism or send `ABORT`
    pub async fn scan_pass_with(
        &mut self,
        windows: &[Window],
        timeout: Duration,
        samples: &mut Samples,
        mut on: impl FnMut(Progress, &Samples) -> ControlFlow<()>,
    ) -> Result<Pass, Error> {
        let started = self.start_pass(windows, timeout).await?;
        let layout = started.layout.clone();

        let total = layout.total_bytes();

        // The scan is valid from here, and nothing above the read closes one,
        // so a stream we cannot decode has to stop it on the way out
        let curves = self.curves();
        let mut decoder = match pass::decoder(&layout, curves.as_deref()) {
            Ok(decoder) => decoder,
            Err(e) => {
                self.abandon_scan().await;
                return Err(e);
            }
        };
        samples.resize_for(&decoder);

        let timing = Timing::default();
        let mut decoding = Duration::ZERO;
        let mut truncation = TruncationState::new();
        let reader_layout = layout.clone();

        // Strips and decodes one chunk, and says how far the pass has got
        let mut bytes = 0u64;
        let mut decode = |chunk: &mut Vec<u8>, samples: &mut Samples| -> Result<Progress, Error> {
            bytes += chunk.len() as u64;
            strip_truncation(chunk, &mut truncation, &layout);
            let pushed = Instant::now();
            let decoded = decoder.push(chunk, samples);
            decoding += pushed.elapsed();
            decoded?;
            let (rows, cols) = decoder.shape();
            Ok(Progress {
                bytes,
                total,
                blocks: decoder.decoded(),
                columns: decoder.columns(),
                rows,
                cols,
            })
        };

        // Natively a separate thread reads the unit, so the unit does not wait while a chunk decodes
        #[cfg(not(target_arch = "wasm32"))]
        thread::scope(|scope| {
            let (full_tx, full_rx) = mpsc::channel::<Chunk>();
            let (empty_tx, empty_rx) = mpsc::channel::<Vec<u8>>();
            let timing = &timing;
            scope.spawn(move || {
                super::block_on(read_chunks(
                    self,
                    &reader_layout,
                    &full_tx,
                    &empty_rx,
                    timing,
                ))
            });

            loop {
                let waited = Instant::now();
                let msg = full_rx.recv();
                Timing::add(&timing.idle, waited.elapsed().as_nanos() as u64);

                let mut chunk = match msg {
                    Ok(Chunk::Data(buf)) => buf,
                    Ok(Chunk::End) | Err(_) => return Ok(()),
                    Ok(Chunk::Failed(e)) => return Err(e),
                };
                let decoded = decode(&mut chunk, samples)?;
                let _ = empty_tx.send(chunk);
                if on(decoded, samples).is_break() {
                    return Err(Error::Cancelled);
                }
            }
        })?;

        // A browser has no reader thread, so it reads and decodes one chunk at a time
        #[cfg(target_arch = "wasm32")]
        {
            let mut chunks = self.image_chunks(&reader_layout)?;
            let mut buf = Vec::with_capacity(chunks.capacity());
            loop {
                let reading = Instant::now();
                let filled = chunks.fill(&mut buf).await;
                Timing::add(&timing.read, reading.elapsed().as_nanos() as u64);
                match filled {
                    Some(Ok(got)) => {
                        Timing::add(&timing.chunks, 1);
                        Timing::add(&timing.bytes, got as u64);
                    }
                    Some(Err(e)) => return Err(e),
                    None => break,
                }
                let decoded = decode(&mut buf, samples)?;
                if on(decoded, samples).is_break() {
                    return Err(Error::Cancelled);
                }
            }
        }

        // `starved` is the only one of these the unit can feel: it is time we
        // spent not asking for data, with its buffer filling behind the stage
        debug!(
            blocks = decoder.decoded(),
            complete = decoder.complete(),
            chunks = Timing::get(&timing.chunks),
            bytes = Timing::get(&timing.bytes),
            read_ms = Timing::get(&timing.read) / 1_000_000,
            starved_ms = Timing::get(&timing.starved) / 1_000_000,
            decode_ms = decoding.as_millis(),
            idle_ms = Timing::get(&timing.idle) / 1_000_000,
            "pass"
        );
        if !decoder.complete() {
            warn!(
                blocks = decoder.decoded(),
                "the unit gave less than the pass promised"
            );
        }
        let (rows, cols) = decoder.shape();
        Ok(Pass {
            layout: started.layout,
            cooperation: started.cooperations,
            complete: decoder.complete(),
            blocks: decoder.decoded(),
            rows,
            cols,
        })
    }

    /// Scan everything loaded at the lowest resolution
    ///
    /// Builds its own windows from the capabilities (whole strip, lowest dpi,
    /// one channel per color), exposed as Nikon Scan exposes them for `film`
    pub async fn scan_thumbnail(
        &mut self,
        samples: &mut Samples,
        film: Film,
    ) -> Result<Pass, Error> {
        self.scan_thumbnail_with(samples, film, |_, _| ControlFlow::Continue(()))
            .await
    }

    /// The same as [`Self::scan_thumbnail`], letting `on` cancel by returning `Break`
    pub async fn scan_thumbnail_with(
        &mut self,
        samples: &mut Samples,
        film: Film,
        on: impl FnMut(Progress, &Samples) -> ControlFlow<()>,
    ) -> Result<Pass, Error> {
        if !crate::scan::thumbnail::available(self.capabilities()) {
            return Err(Error::Unsupported {
                op: "thumbnail",
                reason: "this unit and adapter do not offer thumbnail scanning".into(),
            });
        }

        let windows = crate::scan::thumbnail::windows(self.capabilities())?;
        let mut windows = self.seed_white_balance(&windows).await?;
        let factors = crate::scan::thumbnail::exposure_factors(self.capabilities(), film);
        for w in &mut windows {
            if let (Some(f), Some(c)) = (factors, meter::color(w)) {
                w.exposure = meter::scale(w.exposure, f[c]);
            }
        }
        debug!(?film, ?factors, "thumbnail exposure");
        self.scan_pass_with(&windows, THUMBNAIL_TIMEOUT, samples, on)
            .await
    }
}

/// Long enough for a whole-strip pass at thumbnail resolution
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(600);

/// Where a pass spent its time, so a unit that pauses can be told from a
/// decoder that will not keep up
///
/// The unit streams while the stage runs and has only its own buffer to hold
/// what we have not taken yet. Nothing is read while the reader waits for a
/// buffer to come back, so `starved` is time we spend not asking for data, and
/// it is the only one of these that stalls the mechanism. `idle` is the other
/// way round: the decoder had nothing to do because the unit had nothing to give
#[derive(Default)]
struct Timing {
    /// In READ, which is the unit's own pace
    read: AtomicU64,
    /// Waiting for the decoder to give a buffer back
    starved: AtomicU64,
    /// The decoder waiting for the reader thread, which a browser does not have
    idle: AtomicU64,
    chunks: AtomicU64,
    bytes: AtomicU64,
}

impl Timing {
    fn add(counter: &AtomicU64, by: u64) {
        counter.fetch_add(by, Ordering::Relaxed);
    }

    fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}

/// Read the whole stream off the unit a chunk at a time, forwarding each chunk
/// down `full` and drawing the buffer to fill from the pool `empty` keeps up
#[cfg(not(target_arch = "wasm32"))]
async fn read_chunks(
    session: &mut Session,
    layout: &Layout,
    full: &Sender<Chunk>,
    empty: &Receiver<Vec<u8>>,
    timing: &Timing,
) {
    let mut chunks = match session.image_chunks(layout) {
        Ok(chunks) => chunks,
        Err(e) => {
            let _ = full.send(Chunk::Failed(e));
            let _ = full.send(Chunk::End);
            return;
        }
    };

    let mut pool: VecDeque<Vec<u8>> = (0..POOL).map(|_| vec![0u8; chunks.capacity()]).collect();

    loop {
        let mut buf = match pool.pop_front() {
            Some(buf) => buf,
            None => {
                let waited = Instant::now();
                let buf = match empty.recv() {
                    Ok(buf) => {
                        trace!("got empty buffer");
                        buf
                    }
                    Err(_) => return,
                };
                Timing::add(&timing.starved, waited.elapsed().as_nanos() as u64);
                buf
            }
        };

        let reading = Instant::now();
        let filled = chunks.fill(&mut buf).await;
        Timing::add(&timing.read, reading.elapsed().as_nanos() as u64);

        match filled {
            Some(Ok(got)) => {
                Timing::add(&timing.chunks, 1);
                Timing::add(&timing.bytes, got as u64);
            }
            Some(Err(e)) => {
                let _ = full.send(Chunk::Failed(e));
                let _ = full.send(Chunk::End);
                return;
            }
            None => {
                let _ = full.send(Chunk::End);
                return;
            }
        }
        if full.send(Chunk::Data(buf)).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::image::Layout;

    /// Four pixels of three 16-bit colors, read twice, with three bytes
    /// attached to each reading
    fn layout(readings: u8) -> Layout {
        Layout {
            lines: 2,
            readings_per_line: readings,
            truncated_bytes_line: (0, 3),
            ..Layout::single_line(4, 2, vec![1, 2, 3])
        }
    }

    /// One line of `layout`. The valid bytes count up, the attached ones are
    /// 0xFF
    fn wire(l: &Layout) -> Vec<u8> {
        let mut wire = Vec::new();
        let mut n = 0u8;
        for r in 0..l.readings() {
            let pad = l.truncated_bytes(r).1 as usize;
            for _ in 0..l.bytes_per_reading(r) as usize - pad {
                wire.push(n);
                n = n.wrapping_add(1);
            }
            wire.extend(vec![0xFF; pad]);
        }
        wire
    }

    #[test]
    fn each_reading_of_a_line_is_stripped_on_its_own() {
        let l = layout(2);
        let mut buf = wire(&l);
        assert_eq!(buf.len(), 54);

        strip_truncation(&mut buf, &mut TruncationState::new(), &l);

        assert_eq!(buf.len(), 48);
        assert!(!buf.contains(&0xFF));
        assert_eq!(buf, (0..48).collect::<Vec<u8>>());
    }

    /// The state keeps a reading that a chunk boundary divides
    #[test]
    fn a_chunk_that_ends_inside_a_reading_picks_up_where_it_left_off() {
        let l = layout(2);
        let whole = wire(&l);
        let mut state = TruncationState::new();

        let mut out = Vec::new();
        for part in whole.chunks(7) {
            let mut buf = part.to_vec();
            strip_truncation(&mut buf, &mut state, &l);
            out.extend_from_slice(&buf);
        }

        assert_eq!(out, (0..48).collect::<Vec<u8>>());
    }

    /// The unit attaches its own count to the reading that includes infrared
    #[test]
    fn a_reading_with_infrared_strips_the_count_of_its_own() {
        let l = Layout {
            lines: 2,
            readings_per_line: 2,
            truncated_bytes_line: (0, 3),
            truncated_bytes_once: (0, 5),
            ..Layout::single_line(4, 2, vec![9, 1, 2, 3])
        };
        let mut buf = wire(&l);
        assert_eq!(buf.len(), 37 + 27);

        strip_truncation(&mut buf, &mut TruncationState::new(), &l);

        assert_eq!(buf, (0..56).collect::<Vec<u8>>());
    }

    /// A pass that reads a line one time strips the line as a whole
    #[test]
    fn one_reading_a_line_is_the_line_itself() {
        let l = layout(1);
        let mut buf = wire(&l);
        assert_eq!(buf.len(), 27);

        strip_truncation(&mut buf, &mut TruncationState::new(), &l);

        assert_eq!(buf, (0..24).collect::<Vec<u8>>());
    }
}
