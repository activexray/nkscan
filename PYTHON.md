# nkscan for Python

We include python bindings to the library component via PyO3.
Most useful library features are exported to design python-based applications and GUIs.
Data is passed from rust to python with zero-copy numpy pointers, so we should keep some semblance of speed (although you get what you pay for with python).

The bindings need Python 3.13+.

## Building from scratch

```bash
pip install maturin
maturin develop --features python   # editable install into the active venv
# or: maturin build --release --features python --out dist
```

You can also just install from PyPI with

```bash
pip install nkscan
```

## Quick start

```python
import nkscan

device = nkscan.list_devices()[0]
session = nkscan.Session.open(device)
# or, if you already know where it is: nkscan.Session("/dev/sg4")

if not session.media_loaded():
    session.load()

film = "negative"
discovery = session.discover_frames(film=film)  # add format="66" where the holder can't tell on its own
print(discovery.frames)  # [(top, left, bottom, right), ...]

result = session.scan_frame(
    discovery.frames[0], film=film, base_density=discovery.base_density, clean=True
)
red = result.colors["red"]        # numpy uint16, shape (rows, cols)
print(result.dpi, red.shape, red.dtype)

session.close()  # or use Session as a context manager
```

## What the scanner can do

`session.capabilities` reports what the attached unit offers, so a GUI can hide controls it does not have rather than failing once a scan is under way.

```python
caps = session.capabilities
print(caps.vendor, caps.product, caps.optical_dpi)

if not caps.multi_line:
    hide("superfine")        # this unit never reads three lines at once
if not caps.thumbnail:
    hide("keep thumbnail")   # discovery takes no thumbnail pass
if not caps.eject:
    hide("eject")            # the operator takes the holder out by hand
if not caps.autofocus:
    hide("autofocus")
if not caps.film_formats:
    hide("film format")      # the holder sets the format, or the framing uses none
```

`x_dpi_range`, `y_dpi_range`, `focus_range`, `max_samples` and `max_frames` bound the controls that take a number. `framing` says how frames are found ("published", "thumbnail", "perforation" or "address"), and `interleavings` lists the reading modes offered.

`film_formats` lists the formats to offer for the loaded holder or adapter, as `discover_frames` takes them. It is empty where the holder or adapter sets the format. `film_format` is the format it sets, or `None`.

## Metering

`scan_frame` and `meter_frame` meter the frame as Nikon Scan does: a prescan, then the film curve for a negative or full scale for a positive. Give them the same values as `discover_frames`:

- `film`: "positive" (the default), "slide", "negative", "kodachrome" or "mono".
- `format`: the film format. On the LS-8000 and LS-9000, the format sets the part of the frame that is metered. On a 35mm unit, the adapter, the holder and the film set that part, and the format is used only when the adapter is not known.
- `base_density`: `Discovery.base_density`, the film base density off the thumbnail. `None` uses Nikon Scan's defaults. On the LS-8000 and LS-9000, `Discovery.base_density` is always `None`, because Nikon Scan uses the defaults on these units.

`meter_area` selects the part of the frame to meter: `(top, left, bottom, right)` in fractions of the frame, with the same axes as `frame`. `None` uses the native area, which is Nikon Scan's for the adapter, film and format. Infrared always uses the whole frame. Do not include the film holder or the perforations in the area, because they change the exposure:

```python
def fractions(frame, area):
    """`area`, a rectangle in the same addresses as `frame`, as a `meter_area`"""
    top, left, bottom, right = frame
    height, width = bottom - top, right - left
    return (
        (area[0] - top) / height,
        (area[1] - left) / width,
        (area[2] - top) / height,
        (area[3] - left) / width,
    )

session.scan_frame(frame, film=film, meter_area=(0.05, 0.05, 0.95, 0.95))
```

`top` and `bottom` are along the feed, which is the width of the scan. `left` and `right` are along the sensor, and `left` is the last row of the scan.

`lock_white_balance` decides whether the channels are metered together or one at a time. It defaults to `Capabilities.locks_white_balance(film)`. Color negative meters each channel separately, which takes the orange mask off before the ADC. Slide, Kodachrome and black and white keep the factory balance. `caps.hardware_metering` is `False` on every unit seen, so metering happens here and not in the scanner.

Every `scan_frame` meters its own frame unless it is handed `exposures`. To expose a batch the same way, meter one frame and pass its exposures to the rest. `meter_frame` meters without scanning; ask for `infrared` there if the scans take the infrared plane or clean:

```python
metering = dict(film=film, base_density=discovery.base_density)
exposures = session.meter_frame(frames[1], infrared=True, **metering)
for frame in frames:
    session.scan_frame(frame, infrared=True, exposures=exposures)
```

## Focus

By default, `scan_frame` autofocuses on the center of the frame. Use `focus` to change this:

- `"auto"`: the unit focuses on the center of the frame. This is the default.
- `(x, y)`: the unit focuses on this point. Each value is a fraction of the frame size.
- An int: the lens moves to this position. The position must be in `caps.focus_range`.
- `"hold"`: the lens does not move.

`focus_frame` focuses without a scan. To focus one time for a batch, focus on one frame and scan all frames with `"hold"`:

```python
focused, position = session.focus_frame(frames[1])  # ("focused", 210)
for frame in frames:
    result = session.scan_frame(frame, focus="hold")
```

`ScanResult.focused` gives the focus result:

- `"focused"`: the unit reached focus, or the lens moved to the position.
- `"not_reached"`: autofocus did not reach focus. The scan continued at the last lens position.
- `"skipped"`: `focus` was `"hold"`.

`ScanResult.focus_position` gives the lens position during the scan. To control the lens directly, use `autofocus(x, y)`, `focus_to(position)` and `focus_position()`.

## Calibrate

The shading correction drifts while the unit is on, and the drift shows as bands in a scan. `session.calibrate()` measures it again, as the Calibrate button of Nikon Scan does. Remove the film or the holder first, or it raises `MediaError`. It can take 2 minutes.

## Check the result

`ScanResult.complete` is `True` if all blocks of the pass arrived. `ScanResult.blocks` gives the number of blocks that arrived. If a pass is short, the planes contain data only for those blocks.

`Discovery.thumbnail_complete` and `Discovery.thumbnail_blocks` give the same data for the thumbnail pass. `Discovery.contrast` gives the quality of the fallback frame fit, and is `None` where Nikon Scan's search found the frames. Compare it only between strips on the same unit.

## Dust removal

`scan_frame(clean=True)` gives only the cleaned planes. To keep the scan as it is and clean it later, scan with `infrared=True`, then use `clean_dust`:

```python
result = session.scan_frame(frame, film=film, infrared=True)
settings = nkscan.DustSettings(session.capabilities.model, result.dpi, film=film)
cleaned = nkscan.clean_dust(result.colors, result.ir, settings)
cleaned.colors["red"]  # the same bytes as scan_frame(clean=True)
cleaned.mask           # True at each pixel that it rebuilt
```

Save the model, the film and the dpi with the scan, because `DustSettings` needs them. Give `clean_dust` the full frame as it scanned, before a crop, a rotation or a color change.

Every constant is an attribute of `DustSettings`, and you can change it. `bias` sets how much is rebuilt, and `detail_gain` and `dither` set how the rebuilt pixels look. `clean_dust` raises `ValueError` for a value that it cannot use. Give `cleaned.calibration` to the next call to skip the measurement:

```python
settings.bias = 100.0
cleaned = nkscan.clean_dust(result.colors, result.ir, settings, cleaned.calibration)
```

## Color profiles

`session.nikon_profile(film)` returns the bytes of Nikon's ICC profile for this unit and film. It returns `None` if Nikon Scan has no profile for them:

```python
icc = session.nikon_profile("negative")
```

## Nudging frames by hand

`scan_frame` scans the rectangle it is given. The pass is that rectangle at both
ends, so there is nothing to crop afterwards. A rectangle moved along the feed, or
cropped, is put in the unit's frame table before the pass, so it reaches the film
it asks for.

`discover_frames` returns its thumbnail pass, keyed the same way
`ScanResult.colors` is, the feed (Y) address of each thumbnail column, and the X
address of each thumbnail row. Where the holder publishes its frames, the pass is
only a preview:

```python
discovery = session.discover_frames(film=film)
if discovery.thumbnail is not None:
    show_to_operator(discovery.thumbnail)  # dict[str, NDArray[uint16]]
```

Use `discovery.column_addresses` and `discovery.row_addresses` to go between the
two, so the rectangle the operator sees is the rectangle that gets scanned. On the
LS-8000 and LS-9000, the thumbnail shows all strips in the holder, for example both
strips of an FH-835S, so a frame has its own rows as well as its own columns:

```python
from bisect import bisect_left, bisect_right

columns = discovery.column_addresses           # one feed address per column
rows = discovery.row_addresses                 # one X address per row, highest first
top, left, bottom, right = discovery.frames[3]

# the frame's own columns and rows of the thumbnail, to draw or slice a preview tile
first, last = bisect_left(columns, top), bisect_left(columns, bottom)
down = [-x for x in rows]                       # increasing, for bisect
upper, lower = bisect_right(down, -right), bisect_right(down, -left)
tile = {name: plane[upper:lower, first:last] for name, plane in discovery.thumbnail.items()}

# and back, for a frame the operator moved by `n` columns
moved = (columns[first + n], left, columns[first + n] + bottom - top, right)
result = session.scan_frame(moved, film=film)
```

The column addresses never decrease, and the row addresses decrease. On a unit that counts perforations
(`caps.framing == "perforation"`) the columns are not evenly spaced: the thumbnail
is resampled as Nikon Scan resamples it. A column has the address of the film that
Nikon Scan shows in that column. On these units, Nikon Scan lets a frame move
144 columns each way.

`discovery.addresses_per_column` is the spacing of evenly spaced columns, and
`None` on a unit that counts perforations.

## Using the frames again

A new discovery measures the frames again, and the frames can move by some pixels between two discoveries.
To scan the same film in a later session at the same position, keep `discovery.cache` and give it to `resume_frames`.
It returns `None` if the unit, adapter, film or format is different, or if the medium changed. Then discover again:

```python
discovery = session.resume_frames(cache, film=film) or session.discover_frames(film=film)
cache = discovery.cache  # bytes, to keep until eject
```

`session.medium_changes` is the number of times the unit reported that the medium may have changed (`28h-00h`).
The unit reports this when film goes in or out, also when it ejects a strip by itself after a time with no activity.
The count is for this session only.

## Progress and cancellation

Both `discover_frames` and `scan_frame` take a `progress` callback.
Returning `False` cancels the pass in progress; anything else (including `None`) continues.

```python
def on_progress(phase, pass_number, bytes_done, bytes_total):
    print(phase, pass_number, bytes_done, "/", bytes_total)
    return bytes_done < bytes_total // 2  # bail out partway through, for real

session.scan_frame(frame, progress=on_progress)
```

## Live samples

Both `discover_frames` and `scan_frame` also take a `live` callback.
It receives the color columns that the decoder has written since the previous call, so an application can show a frame or a strip while the unit reads it.
The columns arrive from the left, so the part of the buffer that `Progress.columns` counts is whole.

```python
def on_live(columns, cols, bands):
    # bands maps "red", "green", "blue" to (rows, new columns) uint16 arrays
    for name, band in bands.items():
        canvas[:, columns - band.shape[1]:columns] = band

session.scan_frame(frame, live=on_live)
```

`live` runs on the decoding thread, as `progress` does, so keep it quick or copy the band into a queue for another thread.
Returning `False` cancels the pass.
A metering pass does not call `live`.
A band holds raw samples: the infrared plane, debanding and dust removal are not applied.

## Logging

`nkscan.init_logging(level, path)` sends the library's log to stderr, or appends it to `path`. Call it again to change the level or the file, or with `"off"` to stop:

```python
nkscan.init_logging("debug", "nkscan.log")
nkscan.init_logging("off")
```

`RUST_LOG` overrides `level`, and can set it per module, for example `nkscan::cdb=trace`.

## Errors

Everything raises a subclass of `nkscan.ScannerError`. `TransientError` (and its children `TransportError`, `DeviceBusy`) is what's worth retrying.
`UnsupportedError` carries `.op` and `.reason` attributes.

```python
try:
    session.scan_frame(frame)
except nkscan.ScanCancelled:
    pass
except nkscan.TransientError:
    retry()
```

## The stub

`nkscan.pyi` is auto generated, not hand-written `src/python.rs`.
Regenerate it after changing the bindings:

```bash
cargo run --features python --bin stub_gen
```

CI fails if it's stale.
