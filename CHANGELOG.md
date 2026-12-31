# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `Decoder::columns()` reports the number of feed columns written into the samples so far.
- `Progress` has `columns`, `rows` and `cols`, which give the geometry of the decoded part of the pass.
- `Session.scan_frame` and `Session.discover_frames` take a `live` callback. It receives `(columns, cols, bands)` for the color columns decoded since the previous call, so a caller can show a frame or a strip while it is read. A band is raw samples.
- `scan::pass::live_columns` and `scan::pass::band` cut the columns decoded since the previous call out of a plane, the step a live callback does.
- `examples/live_preview.rs` writes the strip to a PPM as it decodes, with `framing::discover_with`.

### Changed

- **Breaking:** the progress callbacks of `scan_pass_with`, `discover_with`, `scan_frame_with`, `autoexpose_frame_with` and `meter_frame_with` also receive `&Samples`, so a callback can read the decoded part of the pass.

## [0.24.1]

### Fixed

- A scan never overwrites a file. If there is a gap in the file numbers, the scan fills the gap and then skips the numbers in use. Before, it overwrote the files after the gap.
- Progress and log messages show the frame's position on the film when you use `--frames`.
- `--frames 0` gives an error and does not panic.

## [0.24.0]

### Added

- `clean_dust` in Python removes dust from a saved scan and its infrared plane, with the same result as `scan_frame(clean=True)`. It also gives a mask of the pixels that it rebuilt. `DustSettings` has every constant of dust removal, and `dust::Settings` is the same in Rust.

### Changed

- The number of threads cannot change the dust removal calibration.
- **Breaking:** `dust::calibrate` and `dust::clean` use `dust::Settings`, not a film and `dust::Options`. `dust::clean` can also fill a mask. `dust::Params` is private.

## [0.23.0]

### Added

- Sometimes the default in-scanner debanding doesn't always work 100%. This release adds our own debanding pass by measuring the per-channel row variance across the CCD lines and corrects for it. This is enabled by default, can be disabled with `--no-deband`, and only runs on multi-line scans.

### Fixed

- On the LS-9000, a multi-sample scan with infrared does not read past the end of the image. Before, the unit refused that read with `05h-2Ch-00h`.

### Changed

- Dust removal uses approximately half the memory for its work: 100 MB, not 188 MB, for a 6x6 frame at 4000 dpi. If it calibrates on the full frame, it does not make copies of the planes. Before, these used 640 MB for that frame.
- If a frame is larger than the one before it, the image buffers do not keep twice the memory that they need.
- **Breaking:** `scan::frame::Options` has the new public field `deband`. Code that sets every field must also set this field.

## [0.22.0]

### Added

- `--focus` selects how nkscan focuses each frame. `auto` is the default. `hold` does not move the lens. A number moves the lens to that position (#49).
- `--meter-crop` meters a smaller area in the center of the frame. The value is the fraction of the width and the height that nkscan removes from the native area, from 0 to 0.99. The native area is the area that Nikon Scan meters for the adapter, the film and the format. The default is 0, which meters the full native area (#74).
- `Metering::area` selects the part of the frame to meter. This is the native area with a crop, or a rectangle in fractions of the frame. In Python, `scan_frame` and `meter_frame` accept the rectangle as `meter_area` (#74).
- `nkscan calibrate`, `Session::calibrate` and `calibrate` in Python measure the shading correction again, as the Calibrate button of Nikon Scan does. Use it if scans show bands after the unit is on for a long time. If film or a holder is in the unit, it does not start.

### Fixed

- At power-on, a unit can report a mechanical error (`02h-04h-02h`) and then initialize again. `Session::open` now waits for the unit. Before, it failed (#69).

### Changed

- Dust removal uses `fearless_simd` to select its vector instructions on x86, ARM and WebAssembly. On x86, the result does not change. A CPU with AVX-512 but without the Ice Lake set, such as Skylake-X or Cascade Lake, now uses AVX2. On such a CPU, dust removal takes approximately 15% more time.
- **Breaking:** `protocol::sense::Intervention` has the new variant `MediumLoaded`.
- **Breaking:** `scan::meter::Metering` has the new public field `area`. Code that sets every field must also set this field.

## [0.21.1]

### Fixed

- For the FH-869M, FH-869S and FH-869G holders, `FilmFormat::choices` gives all five 120 formats: 645, 66, 67, 68 and 69. Before, it gave only 66, 67 and 69. Thus nkscan refused the automatic format for 6x4.5 film with `try: 66, 67, 69` (NegPy #1717).
- For the FH-835M and FH-835S holders, the automatic format is 135. These are 35mm holders. Before, nkscan gave the 120 formats for them and refused the automatic format.
- Frame discovery with no holder loaded stops with `No film or holder is loaded`. Before, the unit scanned its empty opening, and nkscan measured frames in that scan. The unit then refused the frame table with `05h-26h-00h`. This occurred when the user put a holder back in after an eject (NegPy #1766).
- Frame discovery on a strip with no gap between frames measures no frames. Before, the frame search panicked with `index out of bounds: the len is 0 but the index is 0`. The cause was that the port of Nikon Scan's `ComplementBoundary` read the first boundary of an empty list (NegPy #1766).
- In Python, a panic in a session call closes that session. Before, every later call on the session panicked with `PoisonError`, until the program restarted. `close` also works after a panic.

## [0.21.0]

### Fixed

- Autofocus on an LS-40, LS-4000, LS-50 or LS-5000 aims at the middle of the frame. Before, it aimed at X 0, the left edge. The cause was that nkscan limited the point to the C1h address range, which is 0 to 0 in X on these units (#77).
- An X crop on an LS-40, LS-4000, LS-50 or LS-5000 keeps its left edge. Before, nkscan moved the window origin to X 0. Thus the scan started at the left edge of the frame and stopped at the right edge of the crop (#77).
- On an LS-8000 or LS-9000 with a holder, a crop that starts past X 8963 keeps its left edge. Before, nkscan moved the origin to 8963, the C1h address maximum. Now the sensor width limits the X origin, as in the firmware (#77).
- On an LS-8000 or LS-9000, nkscan scans a frame at the position that the caller asks for, also when no 88h frame holds it. Examples are a frame that the caller moved and a frame across two frames. nkscan moves the 88h frame that overlaps it most to hold it. Nikon Scan does the same when the user moves a frame. Before, the stage homed to reach the window, and autofocus refused a point outside the frames.

### Removed

- **Breaking:** `scan::thumbnail::LinePitch::computed`, `dust::from_density`, `protocol::caps::set_window::SetWindowFunction::permits` and `protocol::cdbs::GetWindow::single` are removed. nkscan did not use them. The `wide` dependency is removed with `from_density`.

## [0.20.0]

### Fixed

- A multi-sample infrared pass from an LS-4000 or LS-8000 decodes correctly. These units and the LS-50 send infrared in every reading of a line. Only the LS-5000 and LS-9000 send it in the first reading alone (#82).

### Changed

- When no clear film measures the red leakage into infrared, `--clean` uses the leakage of Nikon's ICE engine for the film type: 0.14 for slides and 0.17 for negatives. Before, it used none.
- `--clean` is about ten times faster. A 2048 x 2048 frame takes 0.12 s on one thread and 15 ms on 24 threads. Nikon's ICE engine takes 0.75 s on one thread. It uses AVX2, AVX-512, NEON or SSE2. The result is the same to within float rounding.
- When an SA-21 cannot feed a strip, as at torn perforations, nkscan reports a feed failure. Before, it reported a hardware error.
- **Breaking:** `protocol::sense::Failure` has the new variant `Feed`.
- **Breaking:** `Quirks::INFRARED_EVERY_READING` is now `Quirks::INFRARED_FIRST_READING`, and the LS-5000 and LS-9000 have it.
- **Breaking:** `dust::calibrate` and `scan::clean::clean_frame` take the `Film`.
- **Breaking:** `dust::gate`, `dust::confidence`, `dust::decide` and `dust::reconstruct_core` are removed. Use `dust::clean`.

## [0.19.0]

### Added

- The CLI keeps the frames and the thumbnail of each unit until eject. A later run on the same film does not take a thumbnail pass, and the frame goes to the same position. On the LS-50, two runs put the frame 0.01 px apart. Before, two runs put it up to 4 px apart. The file is in `$XDG_CACHE_HOME/nkscan` on Linux, `~/Library/Caches/nkscan` on macOS and `%LOCALAPPDATA%\nkscan\cache` on Windows. `nkscan eject` removes it.
- `--rediscover` finds the frames again, also when the film did not change.
- `Discovery::to_bytes` and `scan::cache::resume` keep a discovery for a later session. The library does not write files. The caller keeps the bytes. `resume` gives `None` when the unit, adapter, film or format is different, when the medium changed, or when the frame table in the unit is different.
- `Session::medium_changes` gives the number of `28h-00h` unit attentions. Each one means that a holder or strip went in or out (#66).
- Python: `Discovery.cache`, `Session.resume_frames` and `Session.medium_changes`.

### Changed

- `Session::eject` and a `28h-00h` unit attention clear the frame table that the session keeps.

## [0.18.0]

### Added

- The LS-50 can multi-sample. Use `--samples` 2 to 16, with or without infrared. Its SET WINDOW page does not set the multi-reading bit. It reads infrared again on every reading. Python's `max_samples` is 16 on an LS-50.
- `Quirks`, `Model::quirks` and `Identity::quirks` list what the firmware of a model does that its pages do not say.
- `Layout::sample_bits` gives the bits in a decoded sample.

### Changed

- The decoder scales an average of more than one reading to 16 bits before it rounds the average. Thus the average keeps the precision that the readings add. A pass of one reading keeps the depth of the unit. On a 16-bit unit, the average does not change.
- A unit can ask for a cooperation job again after a different job. nkscan refuses a unit that asks for the same job two times in sequence.
- **Breaking:** `Layout` has a public `infrared_per_reading` field. A multi-reading pass from `Session::scan_pass` gives 16-bit samples. Its `Image::bits` is 16.

## [0.17.0]

### Added

- The library builds for `wasm32-unknown-unknown` and drives USB scanners over WebUSB. `.cargo/config.toml` sets the cfg that nusb's WebUSB backend needs.
- `device::request` asks the person for a USB scanner. In a browser it shows the WebUSB chooser. Natively it gives the first USB scanner attached.
- `Session::close` stops an unread pass and releases the unit. In a browser, `Drop` cannot do this.
- `Transport::close` releases the unit and finishes when the release is complete. A browser cannot open the unit again before then.
- `Model::usb_products` gives the USB product IDs of the USB models.

### Changed

- **Breaking:** the Rust API that talks to a unit is async. `Transport::execute` returns a boxed future, and `device::list`, `device::Device::open`, `device::Selector::open`, `Session::open`, the `Session` methods that send a command, `session::probe`, and the `scan::frame` and `scan::framing` entry points are `async fn`. Natively the futures block, so `pollster::block_on` runs them. The CLI and the Python API do not change.

## [0.16.0]

### Added

- `Discovery.row_addresses` gives the X address of each thumbnail row, as `column_addresses` gives the Y address of each column. Use both to find a frame on the thumbnail.

### Changed

- **Breaking:** `dust::Options` has no `metering_target`, and `dust::theta_for_metering_target` is removed.
- On the LS-8000 and LS-9000, negatives are metered with the default film base density, as in Nikon Scan. LS9000.md3 has no base density measurement from the thumbnail. `Discovery.base_density` is `None` on these units.

### Fixed

- On the LS-8000 and LS-9000, the thumbnail now covers all strips in the holder. For all holders other than the FH-869S and FH-869G, Nikon Scan reads the full addressable area in one pass. Before this change, the thumbnail of an FH-835S had only the first strip, and the frames of the second strip were at the same place on the thumbnail as the frames of the first strip.
- With an FH-816 that has more than 15 frames, the frames after the fifteenth are now read from INQUIRY pages C9h to CBh. Before this change, the probe failed.
- On the IA-20, the thumbnail now has one Y boundary for each loaded frame, as in Nikon Scan. Before this change, it was one address shorter.
- For negatives in the FH-869M, the thumbnail exposure is now Nikon Scan's dense negative exposure. Before this change, it was the exposure for negatives in the FH-869S.

- `--clean` now removes fine scratches. The gate bias no longer changes with the infrared metering target: the gate is read against the clear film of the frame, so the exposure cancels, and Nikon Scan meters infrared to the same 85%. Before this change, a pixel was rebuilt only where the infrared was about 17% below clear film, not about 2%, so dust was removed and most scratches stayed.

## [0.15.0]

### Changed

- `Capabilities` has a new field, `holder`, which gives the name of the holder.

### Fixed

- On the LS-40, the prescan is now 290 dpi. The metering crop for 135 and IX240 film on the LS-40 is now the LS-40 crop from LS4000.md3. Before this change, the prescan was 285 dpi, and the crop was the LS-4000 crop, changed to the LS-40 resolution.
- On the LS-40, LS-4000, LS-50 and LS-5000, the adapter, the holder and the film now select the metering crop, as in Nikon Scan. Before this change, positives used the negative crop. For a positive in a strip adapter, metering now uses the full width of the frame. A positive in the FH-3 holder has its own crop. For a positive in other holders, in the slide feeder or in the IA-20, metering uses the full prescan.

## [0.14.3]

### Fixed

- The metering crop for 135 and IX240 film now changes from Nikon's 4000 dpi dots to dots at the optical resolution of the unit. Before this change, the crop on a 2900 dpi LS-40 was not at the center of the frame.

## [0.14.2]

### Fixed

- When a unit sets neither line bit in `Address` byte 4, a READ now ends on a whole line, as Nikon Scan's READs do. On an LS-4000 with the SA-30, READs that ended mid-line gave more 8Eh records than lines, and frames were registered further off along the roll. When one line is too large for one READ, a READ ends on one reading of a line. If one reading is also too large, the scan is refused.
- A READ can now be up to 1 MB on Windows, macOS and USB, and on Linux when the kernel allows it. A READ is larger than before only when one line or reading is larger than the usual READ size: 128 KB, or the sg reserved buffer on Linux.

## [0.14.1]

### Added

- `framing::cartridge`, true for a unit with LOAD that keeps the same film behind the gate, as the IA-20 does.

### Changed

- `framing::self_feeding` uses the addressing kind, byte 17 of the address page, and not the frame count.

### Fixed

- `nkscan scan` on an IA-20 loaded the same APS cartridge again after the eject, and did not stop. Now it asks for the next cartridge, then loads it (#72).

## [0.14.0]

### Added

- `Discovery::column_addresses`, the feed address of each thumbnail column, at the line Nikon Scan shows for it. Also in Python.
- `FilmFormat::choices`, the film formats to offer for the loaded holder or adapter.
- Python `Capabilities.film_format` and `Capabilities.film_formats`.

### Changed

- **Breaking:** `Discovery` has the new field `column_addresses`.

## [0.13.0]

### Added

- `scan::boundary`, a port of Nikon Scan's frame search for perforation units and for 120 film.
- `Discovery::base_density`, the film base density from the thumbnail, also in Python.
- `Capabilities::adapter`, the adapter name from FRU page 01h.
- `Selector::open`, which opens a scanner on the handle that probed it.
- Python `init_logging` takes `path`, a file to append to. A later call changes the level and the destination, and `"off"` stops the log.

### Changed

- **Breaking:** `framing::discover`, `discover_with`, `Session::scan_thumbnail` and `scan_thumbnail_with` take the film. Python `discover_frames` takes `film`.
- **Breaking:** `Metering` gives the film, format, base density and white balance lock. `frame::Options::metering` replaces `lock_white_balance`, and `Session::autoexpose*` and `frame::meter_frame_with` take a `&Metering`.
- **Breaking:** `thumbnail::frames` takes the format and the film. `thumbnail::frames_type2`, `LinePitch::measured` and `LinePitch::line_at` are removed.
- **Breaking:** `Metering::target` and `max_passes` are removed. `meter::INFRARED_TARGET` is the infrared target.
- **Breaking:** `SelectError` has an `Open` variant for a scanner that does not open.
- **Breaking:** Python `scan_frame` and `meter_frame` take `film`, `format` and `base_density`. `lock_white_balance` defaults to the value for the film.
- Frames are found with Nikon Scan's search on perforation units and on 120 film.
- Metering and the thumbnail exposure are Nikon Scan's, for the film and the format.
- On a perforation unit, `Discovery::thumbnail` is resampled and `Discovery::line_pitch` is `None`.
- With published frames, discovery takes a thumbnail pass where Nikon Scan takes one, as a preview.
- Python `Session(location)` and the CLI open the scanner one time, not two times.

### Fixed

- Python `init_logging` writes to stderr, as documented. It wrote to stdout. The lines have no ANSI colors.
- A custom `--format` length on a unit other than an LS-8000/9000, or longer than 6x9, is refused. It was scanned at the gate length.
- A USB READ that starts in the middle of an image line no longer fails. Seen on an LS-40.
- 6×7 and 6×8 frames are 11016 and 12204 dots long, as in Nikon Scan.
- A `Boundary` rectangle was one line and one column short on the wire.
- `Identity::is_mf_scanner` panicked on an unknown product.

## [0.12.0]

### Added

- `Pass::image` and `decode::filled_columns`, the image and the columns a pass filled. `Image` gains `stride` and `Image::partial` for them.
- `frame::meter_frame_with`, and `Session.meter_frame` in Python, meter a frame without scanning it. The exposures go back into `scan_frame`, so a batch can meter one frame and expose the rest the same way.
- `frame::Options::focus` sets how `scan_frame` focuses. `frame::focus_frame` focuses without a scan. `Scanned` gives the focus result and the lens position. `Session::focus_position` reads the lens position.
- `Discovery::contrast` gives the quality of the frame fit on the thumbnail.
- `Recipe::new` sets the resolution and the CCD reading mode. The CLI and the Python bindings both use it.
- `profile::Film` implements `FromStr`.
- In Python: `scan_frame(focus=...)`, `Session.focus_frame`, `autofocus`, `focus_to`, `focus_position` and `nikon_profile`. `ScanResult` gains `complete`, `blocks`, `focused` and `focus_position`. `Discovery` gains `contrast`, `thumbnail_complete` and `thumbnail_blocks`.

### Changed

- **Breaking:** `thumbnail::frames` and `frames_type2` also return the contrast of the fit.
- **Breaking:** `frame::Options` has a `focus` field. A struct literal must set it, or use `..Default::default()`.
- **Breaking:** `Layout::granule` is `Layout::granules`, a `Granules` carrying the length a line starts with and the length the rest of it repeats. `Session::read_image` and `read_image_within` take how far into a line the stream already is, since that is what says how long the next READ may be.

### Fixed

- Multi-sampling more than twice with infrared. A READ ends on a reading of a line, not on the whole line, so four samples of an LS-5000's two packed rows no longer ask for a 207872-byte unit no transfer can carry.
- A pass is framed and written at the columns that hold film. The unit pads the rest with zeros, which read flatter than film, so the fit took one for a gap and miscounted, and every file got a black band.
- A fit's gaps have to read like one film, not just flat, so a sky inside a picture is no longer taken for a gap.

## [0.11.0]

### Added

- `init_logging(level=None)` in Python, sending `tracing` output to stderr. `RUST_LOG` overrides `level`, as it does for the CLI.
- A frame moved along the feed, or a crop, can be scanned on a perforation-framed unit. It is put in the unit's frame table first, so the film moves to it.
- `Discovery::line_pitch`, and `Discovery.addresses_per_column` in Python. Both map a thumbnail column to a feed address, so a rectangle drawn on the thumbnail is the rectangle that gets scanned. `thumbnail::LinePitch` is public for it.

### Changed

- **Breaking:** `scan_frame` scans the rectangle it is given. `framing::recentered`, `framing::pass_rect`, `Scanned::frame_lines`, `Options::polarity`, `boundaries::Picture`, `boundaries::start`, `Session::gate_offset` and `Session::take_picture_start` are gone, and Python's `scan_frame` no longer takes `positive` nor returns `ScanResult.frame_columns`.
- **Breaking:** `Session::autoexpose_frame`, `autoexpose_frame_with` and `autoexpose_with` no longer take a picture to find in the pass. The pass is the frame, so metering reads every pixel of it.
- **Breaking:** `thumbnail::frames` and `frames_type2` both answer the `LinePitch` they placed the frames with. `Discovery::line_pitch` reports that pitch rather than computing one again.
- A detected frame's top is the picture centered in the film format, not the picture centered in the scannable range. The two mechanisms that measure a thumbnail now agree on what a frame is.
- Frames are found by the bare film between them, not by their edges, so the film's polarity does not change the answer. Every frame on a strip gets one length and one spacing.
- How many frames a strip holds comes from the fit, not from the caller. An unexposed frame is counted where the film either side of it is. One at the end of the strip is not, because it reads the same as the bare film past the last frame.
- **Breaking:** Python `discover_frames` no longer takes `positive`. The signature is `discover_frames(format=None, progress=None)`, so a call that passed `positive` positionally now passes it as `progress`, where it is ignored.
- **Breaking:** `framing::discover` and `discover_with` no longer take the film's polarity.
- **Breaking:** `thumbnail::frames` and `frames_type2` no longer take the film's polarity.
- **Breaking:** `Layout::bytes_per_line` is every reading of the line, not one of them. `Layout::bytes_per_reading` is the one, and `readings` and `even_readings` describe how a line is split.
- **Breaking:** `Metering::apply`, `measured` and `measure` no longer take a range of columns. The pass is the frame, so there is nothing in it to leave out.
- **Breaking:** `scan::boundaries` is gone, along with `detect`, `Detected`, `locate` and `Polarity`. `scan::strip` finds the frames, and nothing reads a level any more.
- **Breaking:** `FilmFormat::height_mm` is gone. `height_dots` is what the unit takes.
- **Breaking:** `Session::uses_frame_type_2`, `Curves::rows` and `Channel::visible_index` are gone. Nothing called them, and the first keyed off the model name where `framing::Framing::choose` reads the advertised capabilities.
- `Capabilities.max_samples` in Python answers the SET WINDOW page, so a unit that reads a line one time reports 1 and a multi-sample control can be hidden.

### Fixed

- A rectangle handed to `scan_frame` on a perforation-framed unit is scanned where it says. The metering pass used to re-place it onto whichever picture that pass saw, which put it back on the frame the operator had moved away from.
- A frame is placed by the bare film either side of the picture, not by the strength of its edges. The old edge finder could move the film far enough for the picture to run off the start of the pass.
- A pass reads its levels against its own full scale. A 14-bit unit put every level in the bottom quarter of a 16-bit range, so nothing in the pass looked like bare film.
- A frame is scanned at the format the caller asked for, not at the length measured off the picture. That length also set how much film the pass took before the frame, so one short measurement both cropped the scan and moved the film.
- The film formats carry Nikon Scan's own frame lengths in address units, not a rounded millimeter. 135 is 5959, which is the gate a strip feeder publishes as its Y boundary and 1.8 mm longer than the name. A 4000 dpi scan of 35mm is 5959 x 3946, which is the size Nikon Scan writes.
- `Rect` is one past the last line and the last column throughout, and `Boundary::to_bytes` and `from_bytes` convert to the last line and last column the record gives. `FramePosition::rect` counted the record's way, so a perforation-framed scan came back one line and one column short.
- A frame length is converted to thumbnail lines as a length, not as a position. On a unit whose Y range starts above zero the conversion subtracted that start.
- `--samples` above 1 on a unit with no multi-read mode is refused before the stage moves, with `multisampling is not supported`.
- The thumbnail line is measured against the unit's own perforation table, 2-11-8, not computed from the resolution the unit reports.
- The edge of the holder's opening, and the cut end of a strip, no longer stretch the film a fit is measured over. Each is a step across the sensor and reads the same as a picture.
- `DataType::Boundary2` reads back. The transfer length is the valid data plus the record's own header, and `from_bytes` wanted a parameter length a byte shorter than `to_bytes` writes. The probe read that sizes a record now asks for the data header and the record's own header together, for `Boundary`, `Boundary2`, `Perforation` and `Setup` alike.
- The frame table is put back after any pass that wrote one, not only after a pass that corrected a frame's place, and whether the pass finished or failed. A crop, and a frame nudged by hand, left their own table in the unit and the next frame scanned against it read the wrong film.
- Multi-sampling on a unit that attaches invalid bytes to a line. It attaches them to each reading, not to the line.
- Multi-sampling with infrared. The reading that carries infrared has an invalid byte count of its own, in the reserved bytes 15 to 18 of the truncation record.
- The USB transport no longer errors out of a scan when the unit pads the status phase's closing packet to a whole packet size, the same padding already tolerated on a data phase's last packet.

## [0.10.0]

### Added

- `Address::registration_gap` and `Capabilities::reads_lines_at_once_at`. Both answer the multi-line question at one resolution.
- The USB transport traces every CDB and the phase byte that answered it, so `--log trace` shows the exchange.

### Changed

- The Python bindings pick the interleaving the way the CLI does.
- **Breaking:** `Device` has a new `opened` field, so `list` tells a unit in use from one that gave no answer.
- **Breaking:** `Pass` has a new `blocks` field, and a scan that arrives with none of them is an error rather than a black frame.

### Fixed

- The USB transport reads a data IN phase until it has the transfer length the CDB asked for, so a unit that sends one image line at a time no longer stops a pass after one line. The LS-40 does this.
- The USB transport no longer sends 06h (status reception code) before the status. An LS-50 sends the status without it and an LS-40 stops answering after it.
- Command retries for the USB backend, fixing a bug raised by the second phase check in an LS-40.
- A phase check the unit never answers counts as busy, which is what an LS-40 does for seconds at a time.
- A busy USB unit is polled for its phase rather than sent the same command a second time.
- The line gap comes from the page, not from whatever the transport padded after it.
- The last image READ of a pass asks for a whole number of granules, so the unit no longer rounds it up and sends a surplus the phase protocol cannot place.
- A pass refused for its layout or its stream shape stops the scan, rather than leaving one open that refuses every later command with `05h-2Ch`.
- `Session::open` stops a stale scan before RESERVE UNIT, which such a scan refuses.
- A USB handle no longer drains the pipe at open. That drain ends in a read that times out, which costs every open 200 ms on Linux and over two seconds on Windows, where nusb also warns that the cancelled transfer has not come back. A pipe left dirty by a dead process is now found by the first command and cleared before it goes out again.
- One command's timeout covers the whole command. Each step of the phase handshake was given the full timeout of its own, so a command could take several times what the caller asked for.
- The first command of a session gets the ready budget, so a cold unit that stays busy for tens of seconds no longer fails the connect.
- A scan under 4000 dpi on the LS-5000 stopped with `decode is not supported`. Its CCD rows are one optical line apart, so any pitch above 1 puts them on one output line. Such a scan now reads one row at a time.
- A frame table the unit will not hold names the frames and the bytes it refused, rather than reporting `05h-24h` and its sense buffer.
- A strip that measures no frames writes no table, so the run ends with `No frames on this strip` and `--thumbnail` keeps the pass, rather than stopping at `05h-26h` with nothing to show for it.
- The USB transport no longer desyncs on a data IN phase whose length isn't a multiple of the packet size, which multisampling on the LS-5000 can produce. The unit fills out the last packet, and the read that finishes the phase drops that tail. A surplus anywhere earlier is still a stream out of step.
- A stalled bulk endpoint is cleared, so the command that halted it is the only one lost rather than every command after it.

## [0.9.0]

### Added

- Multi-line reading on the LS-5000, which halves scan time. It offers the mode in its SET WINDOW page but never raises `MULTI_LINE`, so the old check could not reach it. `--superfine` still selects single-line, which has no row-to-row banding and no equivalent in Nikon Scan.
- `Capabilities::reads_lines_at_once`, the multi-line test the CLI and the Python bindings now share.

### Changed

- **Breaking:** `Layout` has a new `packed_rows` field.
- `Capabilities.multi_line` in Python answers the SET WINDOW page rather than the cooperation bit, so it no longer reports false on a unit that can read its lines at once.

## [0.8.0]

### Added

- macOS SCSI transport over IOKit, so FireWire units work there through ASFireWire.
- `--lock-wb`, beside the existing `--unlock-wb`. Color negative now meters each channel separately by default, matching Nikon Scan; slide, Kodachrome and black and white keep the factory balance.
- Scanner capabilities are exposed to Python, so a GUI can hide controls the attached unit does not have.
- `Metering::locks_white_balance`, `Session::read_image_within`, and `scan::window::MAX_SAMPLES` is now public.

### Changed

- **Breaking:** `Session::abort` answers whether the unit has the command, rather than `()`.
- **Breaking:** `Attach` has a new `ScsiTask` variant on macOS, so an exhaustive match there needs an arm for it.
- macOS builds use `core-foundation-sys` rather than `core-foundation`.

### Fixed

- Ctrl-c stops a scan in about a second instead of reading out the rest of the frame.
- Cancelling a scan no longer wedges the unit until a power cycle.
- A command that times out no longer breaks every command after it.
- Inserting a film holder no longer ends the run with `timed out after 5s`.
- Metering no longer stalls for fifteen seconds a frame on some holders.
- Ctrl-c gives the film back, unless `--no-eject`.
- Progress bars and log lines no longer overwrite each other, and finished bars no longer pile up.
- No thumbnail bar on units that frame without a thumbnail pass.
- The echoed `^C` and the Enter that answers a prompt no longer stay on screen.
- Ejecting no longer reports a failure when it worked.
- A strip feeder's empty gate no longer aborts a run between strips.
- Frame detection names the frame it drops rather than losing it quietly.
- Frame length self-calibrates from the strip's own edges, so a gate that varies from the nominal format no longer shifts every frame.

## [0.7.0]

### Added

- `scan::framing::discover`/`discover_with`, moving the CLI's frame-discovery dispatch into the library
- `scan::frame::scan_frame`/`scan_frame_with`, the same for one frame's focus/meter/scan/clean sequence.
- `scan::clean::clean_frame`, the dust-removal glue (decimated calibration, falling back to the whole frame).
- `Samples::to_full_scale`, stretching a pass's samples to 16 bits in place.
- `nkscan scan` now runs on top of all four of the above rather than duplicating them.
- `src/python.rs`, the `python` feature's pyo3 bindings. See PYTHON.md.
- `FilmFormat` implements `FromStr`/`Display`, and `FilmFormat::resolve` picks a format from an explicit one or the loaded holder/adapter, replacing the CLI's own copy of that logic.

### Changed

- `scan_pass_with`, `scan_thumbnail_with`, `autoexpose_with` and `autoexpose_frame_with`'s progress closure returns `ControlFlow<()>` now; `Break` cancels with `Error::Cancelled`, draining the rest rather than sending `ABORT`.
- `anyhow` and `tracing-subscriber` moved behind the `cli` feature. Neither was ever used outside `src/bin/`; a library-only build no longer pulls either in.
- `framing::discover_with` resolves a missing `--format` itself now instead of requiring the caller to.

## [0.6.0]

### Fixed

- Type2 perforation framing picked each frame's perforation triple by matching a re-derived address against the table's nearest entry instead of just using the perforation record itself, which has an entry for every thumbnail column.

### Changed

- `FramePosition::new` takes the already-detected top and one `PerforationInformation` record directly, and no longer returns `Option`. `PerfInformation::nearest` is gone; look the record up with the new `PerfInformation::at` instead.
- Per-chunk image READ logging dropped from `debug` to `trace`, and `nusb`'s own per-USB-transfer logging now defaults to `warn`, so `--log debug` isn't drowned out by either.
- Crate-level usage docs added, and broken intra-doc links across the public API fixed, ahead of the crates.io release.

## [0.5.1]

### Fixed

- Perforation framing (`frames_type2`, the SA-21/SA-30 on an LS-5000/LS-50) placed a frame's Y address with a different, un-truncated pitch than the one used to bound it, drifting further off the further a frame sat down the strip. It now reuses the one address the bounds check already computed.

## [0.5.0]

### Fixed

- Lots of little bugs with the old frame-detection algorithm is out, we have rewritten the logic to be way more robust.
- Every 120 format was scanned at the size its name says rather than the size it exposes. 6x4.5 is now 41.5 mm, 6x7 69.5 and 6x8 76.
- 6x9 scans now work
- The SF-210 never scanned anything. Its slides sit in the magazine rather than the gate, so nothing ever read as loaded. Units that advertise LOAD (2-15-3 D1h) are now asked to take film in.
- The IA-20 scanned one frame and ejected the cartridge. Its Y address range spans every frame the loaded film carries, so a 25 exposure roll now comes back as 25 frames.
- An FH-3 strip holder in an MA-21 could not be advanced. The batch waited for the holder to leave the gate, which sliding it along never does. Where the unit has no UNLOAD to give the film back with, the operator presses Enter once they have replaced or advanced it, from [#33](https://github.com/activexray/nkscan/pull/33)

### Added

- Frames that overlap come back as overlapping rectangles, each keeping the edge it was found by, so a strip the transport under-advanced is scanned with the film they share in both.
- Every frame carries a little film either side, up to two percent of the format
- `--format half` for 35mm shot half frame (18 x 24 mm).
- `--format IX240` (or `aps`) now scans APS's 30.2 mm recorded frame
- A feeder works through its magazine a slide at a time, and the batch ends when the unit says the supply is empty

### Changed

- `scan::boundaries::detect` and `scan::thumbnail::frames`/`frames_type2` take the film's polarity rather than an `Option` of it.
- `scan::boundaries::Detected` is the column each frame starts at and the pitch, nothing else.
- `Framing::Caller` is `Framing::Address`, and `framing::single_frame` is `framing::frames`, which returns every frame the address page describes rather than assuming the gate holds one.
- `Session::load` takes film in, mirroring `Session::eject`. Both do nothing where the unit does not advertise the operation.
- A load that found nothing to take is `Intervention::NothingToLoad` rather than `NoMedium`.

## [0.4.5]

### Added

- `nkscan eject`, which ejects whatever is loaded without scanning it.
- `nkscan scan --thumbnail` keeps the framing pass as
  `<basename>_<n>_thumbnail.tiff`, written before detection runs.

## [0.4.4]

### Fixed

- The batch scan loop treated `eject`'s no-op on a mount with no `UNLOAD`,
  such as the MA-21, as ready to go: `media_loaded()` still read true off the
  slide it already had seated, so the same frame was scanned again with no
  prompt at all. It now waits for that slide to actually come out first.

## [0.4.3]

### Fixed

- `Chunks::drain` read past the end of every pass looking for multi-line
  registration seams, whether or not the unit had raised that cooperation.
  The LS-5000 never raises it and never answers that READ either, so metering
  stalled for `MOVE_TIMEOUT` and the unit stopped answering anything after.
  The READ is now sent only once `MultiLineRegistration` actually came off
  the wire.
- `eject` failed on an adapter with no `UNLOAD`, such as a single-slide mount,
  ending an otherwise complete scan in an error. It is now a no-op there.
- `--superfine` silently did nothing on a unit that never raises multi-line
  cooperation, such as the LS-40/LS-50, since the scan was already single-line
  either way. It now says so.

## [0.4.2]

### Added

- Frame discovery for adapters that offer no frame table and no perforation
  read, such as a mount adapter (MA-21) carrying a single slide: the frame is
  the whole opening the address page already describes, so `nkscan scan` runs
  against them instead of refusing to start.

### Fixed

- CCD row-curve correction sized a `CcdData` reply against colors × types
  from the measurement page, when 2-11-10 says a reply is CCD lines × types.
  A unit whose line count differs from its color count, such as LS-50 and
  LS-5000's 2-line CCD against 3 measured colors, scanned every frame
  uncorrected instead.

## [0.4.1]

### Fixed

- An image READ asks for whole lines as the unit transfers them, which counts
  the bytes 2-11-5-3 attaches to each line. A length ending mid-line was rounded
  up to the next whole one by the unit, and the extra bytes were read as the
  status that follows, ending the scan a timeout later on an invalid phase byte.
- A bulk read that returns more bytes than were asked for is an error rather
  than a warning and a truncation. The extra bytes have already been taken from
  the endpoint, so the next read starts partway through the unit's answer.

## [0.4.0]

### Added

- `--clean`, which removes dust and scratches with the infrared channel, an implementation of the pipeline @a6o documented for [openICE](https://github.com/a6o/openICE)
- Coolscan V (LS-50), with the SA-21 and SA-30 adapters, from [#26](https://github.com/activexray/nkscan/pull/26)

### Changed

- A pass's colors come back as one buffer per channel, `Samples::colors`,
  rather than one buffer with the channels interleaved into it. Nothing
  downstream has to stride past two channels it does not want.
- `protocol::data::Image` is `SetupImage`, distinct from
  `protocol::decode::Image` which is what a finished pass actually is.
- Samples are stretched to fill 16 bits once, when a pass lands, instead of
  per sample on the way into a TIFF. A unit that scans 14 bits deep now looks
  the same as a 16-bit one to everything after the pass, which is what lets
  `--clean` work on either: ICE's thresholds are absolute against a 65535
  full scale, so a 14-bit frame left alone reads as one enormous defect.

### Fixed

- `calibrate` returns `None` rather than a NaN when a prescan holds no clear
  film to measure against. The NaN used to reach every downstream constant
  and flag the whole frame as dust.

## [0.3.4]

### Changed

- A pass's samples come back as `protocol::decode::Samples`, color and
  infrared in their own buffers, instead of one `Vec<u16>` with infrared
  interleaved into it. `Session::scan_pass_with`, `scan_thumbnail_with`,
  `scan::thumbnail::frames` and `Image::new` all take it now.

### Fixed

- `nkscan dump` stopped a page's hexdump at its declared length instead of
  printing the padding after it as though it were data.

## [0.3.3]

### Fixed

- The capability pages are walked rather than indexed. Extend bits and length
  prefixes mean the unit decides where each field sits, so a spec's byte
  numbers only hold for the model it documents. Units that spend fewer bytes
  than the LS-9000 had every field after the first short one read a byte early,
  which on an LS-8000 ED refused to scan for want of an autofocus it has.
- A field the page ends before takes its documented default instead of whatever
  the transport padded with.

## [0.3.2]

### Added

- `nkscan dump`, which prints every VPD page for debugging
- Probing now logs what it found: the raw page bytes at trace, and the declared
  page length, host cooperation and EXECUTE operations at debug.

## [0.3.1]

### Added

- `--log`, so verbosity can be set without shell-specific `RUST_LOG=` syntax
  (which cmd.exe and PowerShell don't accept inline). `RUST_LOG` still wins
  when set, since it can target individual modules.

### Fixed

- Color codes no longer leak into redirected or piped output (e.g. a log
  captured for an issue report): ANSI is now gated on stdout actually being a
  terminal.
- On Windows, legacy `cmd.exe`/PowerShell windows not hosted in Windows
  Terminal now render color instead of printing raw escape codes; the process
  opts the console into VT processing at startup.

## [0.3.0]

A complete and total rewrite.
Nothing of the 0.2.0 API survives, so the entry below it describes a crate that no longer exists rather than anything you can still call.
The driver now reads what a unit advertises and works from that, instead of carrying a table of what each model and holder is supposed to be able to do.

### Added

- Four layers with the boundaries actually enforced: `transport` moves SCSI
  bytes, `protocol` is types and parsing with no IO, `session` holds an open
  unit and the state that outlives one command, `scan` decides what a pass
  should do.
- Windows support, through the `scsiscan.sys` class driver, alongside the Linux
  sg path and the nusb USB path that covers all three platforms.
- Frame detection from a whole-strip thumbnail, for the holders that publish
  rectangles with no lengths. The film format is the caller's to supply
  (`--format`); nothing on the wire carries it.
- Host-side metering, for the units that run no AE pass of their own. Scales
  per-channel exposure to the ADC ceiling and takes another pass only when a
  channel came back clipped.
- CCD row-response correction from `DataType::CcdData`, which is the banding a
  three-line pass has and a single-line one does not.
- Autofocus per frame, and the focus position read back so a focus is
  repeatable without focusing again.
- Nikon's own scanner profiles, one per model per film type, embedded and
  converted to take the linear samples a pass produces. See
  `profiles/README.md`: they are not covered by this crate's license.
- `nkscan scan` batches a holder at a time and prompts for the next, writing
  16-bit TIFF with the infrared mask in a file of its own.
- Release binaries for macOS, both Apple Silicon and Intel, alongside the Linux
  and Windows ones. The macOS ones are unsigned, so Gatekeeper quarantines a
  downloaded one until `xattr -d com.apple.quarantine` clears it.
- CI cross-checks every target `rust-toolchain.toml` names. Only the host was
  ever compiled before, so `src/transport/windows.rs` first met a compiler when
  a release tag reached the Windows job and failed there, and the macOS side had
  gone the same way.
- A release asserts its own portability before it uploads anything: statically
  linked on Linux, no VC++ runtime imports on Windows, and no dylib outside the
  system paths on macOS.

### Changed

- Releases are built by GitHub Actions on each platform's own runner, and CI
  runs cargo directly, so neither goes through Nix. The flake stays for devshells
  and to provide binaries as a flake.
- The Linux and Windows binaries are static. musl links the whole libc in and
  `+crt-static` folds in the MSVC runtime, so neither has a system library to
  match on the machine that runs it.

- Sense data is read as what to do next rather than as an error, so polling,
  unit attentions and the vendor cooperation handshake are absorbed by the
  retry loop instead of surfacing to callers.
- A pass is decoded as it streams, into a buffer the caller owns, rather than
  after a scan-sized read.

### Fixed

- The published Linux binary had its ELF interpreter baked to a `/nix/store`
  glibc, so it ran on a Nix machine and nowhere else, failing with "No such file
  or directory" for a file that was plainly there.

### Removed

- The Python bindings, temporarily. There is no `#[pymodule]` on this branch;
  the `python` feature and `pyproject.toml` are kept for when they come back,
  and the jobs that would build and publish a wheel are commented out in both
  workflows.

## [0.2.0] - 2026-08-01

### Added

- Adapter and model vocabulary for all six Coolscans; every scanner Nikon Scan
  supported is now recognized by name (`nkscan --list` reports an attached
  8000, 4000 or IV as undriven rather than staying silent about it).
- `Session::sensed_frames()`, so a host can place frames from what the
  transport reports instead of assuming a pitch; `prepare()` takes
  `offsets_mm` as a sequence, superseding `offset_mm`.
- The overview pass, previously computed and thrown away, is now exposed.
- Support for the SA-30 holder on the LS-50.

### Changed

- Frame placement is picked from what the scanner can actually do rather than
  from absent arguments.
- Refusals are machine-readable: `UnsupportedError` now carries `feature`,
  `reason`, `allowed` and `asked` alongside the message, so callers branch on
  `err.reason == "not_implemented"` instead of on the wording.
- Capabilities are computed from the model and the loaded adapter instead of
  being declared per driver.
- The five options nothing had ever checked are now gated and enforced.
- `nikon::capabilities::Capabilities` was renamed to `nikon::limits::DeviceLimits`.
- The pixel-depth width list was dropped; the bit depth comes off the device
  rather than from a table.

### Fixed

- The LS-5000 sends SCAN with a zero control byte and is no longer "totally
  untested" in the README (only a strip scan is proven; the roll transport,
  multi-sample readout and metering are still inference).
- Page 0xC8 byte 4 is no longer described as an aperture count.

### Removed

- `ResolvedPlacement`, a byte-for-byte copy of `Placement`.
- Three abstractions that were a bool in a costume.
- The pixel-depth width list (this library never downsamples).

## [0.1.0] - 2026-07-30

Initial release.
