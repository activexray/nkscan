//! Scratch: write a strip as it decodes, so the picture can be watched filling.
//!
//! Runs `framing::discover_with` and, on every progress call, writes the part of
//! the thumbnail that has arrived to `live.ppm`. Any viewer that reloads the
//! file shows the strip grow from the left. No sampling of the finished image:
//! this is the `Samples` buffer the decoder is writing, as the callback sees it.
//!
//! ```text
//! cargo run --example live_preview -- <film> <out dir>
//! ```
//!
//! The file is 8 bits a channel, subsampled by `STEP` rows and columns, and
//! written whole on every call, so it stays small enough to rewrite often.

use nkscan::{
    device,
    protocol::decode::Samples,
    scan::{framing, pass::Progress, profile::Film},
    session::Session,
};
use std::{env, fs, io::Write as _, ops::ControlFlow, path::PathBuf};

/// Every `STEP`th row and column of the pass goes into the file
const STEP: usize = 8;

fn write_ppm(path: &PathBuf, p: &Progress, samples: &Samples) -> std::io::Result<()> {
    let cols = p.columns.min(p.cols);
    let (width, height) = (cols.div_ceil(STEP), p.rows.div_ceil(STEP));
    let mut out = Vec::with_capacity(width * height * 3);
    let planes: Vec<&[u16]> = samples.colors.iter().take(3).map(Vec::as_slice).collect();
    for y in (0..p.rows).step_by(STEP) {
        for x in (0..cols).step_by(STEP) {
            for plane in &planes {
                out.push((plane[y * p.cols + x] >> 8) as u8);
            }
        }
    }
    let mut file = fs::File::create(path)?;
    write!(file, "P6\n{width} {height}\n255\n")?;
    file.write_all(&out)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    pollster::block_on(async {
        let args: Vec<String> = env::args().skip(1).collect();
        let film: Film = args
            .first()
            .map(String::as_str)
            .unwrap_or("negative")
            .parse()?;
        let out = PathBuf::from(args.get(1).map(String::as_str).unwrap_or("live"));
        fs::create_dir_all(&out)?;
        let path = out.join("live.ppm");

        let devices = device::list().await;
        let device = devices.first().ok_or("no scanner")?;
        let mut session = Session::open(device.open().await?).await?;
        session.stage().await?;

        let mut samples = Default::default();
        let mut calls = 0usize;
        let discovery = framing::discover_with(&mut session, None, film, &mut samples, |p, s| {
            calls += 1;
            if let Err(e) = write_ppm(&path, &p, s) {
                eprintln!("write {}: {e}", path.display());
                return ControlFlow::Break(());
            }
            println!("{calls}: columns {} of {}", p.columns, p.cols);
            ControlFlow::Continue(())
        })
        .await?;

        println!(
            "{} frames found, {calls} live calls, last picture in {}",
            discovery.frames.len(),
            path.display()
        );
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}
