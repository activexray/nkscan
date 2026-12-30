//! Python bindings, gated behind the `python` feature
//!
//! A thin skin over [`session`](crate::session) and [`scan::frame`](crate::scan::frame):
//! converts arguments, hands the decoded planes to numpy without copying
//! them, and releases the interpreter for however long a call blocks on the
//! scanner.

use crate::{
    device::{self, Device as RustDevice},
    dust,
    error::Error,
    protocol::{
        caps::{
            Capabilities as RustCapabilities,
            film::FilmFormat,
            set_window::{ScanKind, ScanMode},
        },
        data::{Op, Rect},
        decode::Samples,
        model::Model,
        window::Channel,
    },
    scan::{
        self,
        autoexpose::Exposures,
        focus::{Focus, Focused},
        frame::{self, Phase},
        framing::{self, Framing},
        meter::{Area, Metering},
        pass::Progress,
        profile::{self, Film},
        window::{MAX_SAMPLES, Recipe},
    },
    session::{Session as RustSession, block_on},
    transport::Transport,
};
use numpy::{IntoPyArray, PyArray2, PyArrayMethods, PyReadonlyArray2, PyUntypedArrayMethods};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyBytes,
};
use pyo3_stub_gen::{create_exception, define_stub_info_gatherer, derive::*};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::OpenOptions,
    io,
    ops::ControlFlow,
    path::PathBuf,
    sync::{Mutex, OnceLock, PoisonError},
};
use tracing_subscriber::{
    EnvFilter, Registry,
    filter::Filtered,
    fmt::{
        self,
        format::{DefaultFields, Format},
        writer::BoxMakeWriter,
    },
    prelude::*,
    reload,
};

// ----- errors -----

create_exception!(
    nkscan,
    ScannerError,
    PyRuntimeError,
    "Base for every error this crate raises"
);
create_exception!(nkscan, TransientError, ScannerError, "Worth retrying");
create_exception!(
    nkscan,
    TransportError,
    TransientError,
    "The link to the scanner failed"
);
create_exception!(
    nkscan,
    DeviceBusy,
    TransientError,
    "Something else has the scanner"
);
create_exception!(nkscan, DeviceNotFound, ScannerError, "No such scanner");
create_exception!(
    nkscan,
    MediaError,
    ScannerError,
    "Something a person has to go fix"
);
create_exception!(
    nkscan,
    UnsupportedError,
    ScannerError,
    "This unit or adapter cannot do that. Carries `.op` and `.reason`"
);
create_exception!(
    nkscan,
    ScanCancelled,
    ScannerError,
    "A progress callback returned False"
);

impl From<Error> for PyErr {
    fn from(error: Error) -> Self {
        match error {
            Error::Transport(e) => TransportError::new_err(e.to_string()),
            Error::Busy(c) => DeviceBusy::new_err(c.to_string()),
            Error::Media(i) => MediaError::new_err(i.to_string()),
            Error::NotFound => DeviceNotFound::new_err("no such scanner"),
            Error::Unsupported { op, reason } => {
                let err = UnsupportedError::new_err(format!("{op}: {reason}"));
                Python::attach(|py| {
                    let _ = err.value(py).setattr("op", op);
                    let _ = err.value(py).setattr("reason", &reason);
                });
                err
            }
            Error::Cancelled => ScanCancelled::new_err("scan cancelled"),
            Error::Device(fault) => ScannerError::new_err(fault.to_string()),
        }
    }
}

fn closed() -> PyErr {
    ScannerError::new_err("session is closed")
}

// ----- device discovery -----

/// A scanner this library found, and can open
#[gen_stub_pyclass]
#[pyclass(name = "Device", frozen, module = "nkscan")]
pub struct PyDevice(RustDevice);

#[gen_stub_pymethods]
#[pymethods]
impl PyDevice {
    /// Where it is
    #[getter]
    fn location(&self) -> String {
        self.0.attach.to_string()
    }

    /// What to show a person
    #[getter]
    fn name(&self) -> String {
        self.0.name()
    }

    fn __repr__(&self) -> String {
        format!("Device({:?})", self.location())
    }
}

/// Every scanner this library thinks it can drive
#[gen_stub_pyfunction]
#[pyfunction]
fn list_devices() -> Vec<PyDevice> {
    block_on(device::list()).into_iter().map(PyDevice).collect()
}

// ----- logging -----

/// The log layer that `init_logging` installs, with its filter
type LogLayer =
    Filtered<fmt::Layer<Registry, DefaultFields, Format, BoxMakeWriter>, EnvFilter, Registry>;

/// The handle that lets a later `init_logging` change the level and the destination
static LOGGING: OnceLock<reload::Handle<LogLayer, Registry>> = OnceLock::new();

/// Send the crate's `tracing` diagnostics to stderr, or append them to `path`.
///
/// The extension installs no subscriber on its own, so without calling this the
/// `debug!`/`trace!`/`warn!` calls throughout `session`, `scan`, `transport`, and
/// `protocol` go nowhere when `nkscan` is used as a library. `level` sets the
/// default (`"info"` if omitted, `"off"` to stop); `RUST_LOG` always overrides it
/// and can target individual modules the way it does for the CLI, e.g.
/// `nkscan::cdb=trace`. A later call changes the level and the destination.
#[gen_stub_pyfunction]
#[pyfunction]
#[pyo3(signature = (level=None, path=None))]
fn init_logging(level: Option<&str>, path: Option<PathBuf>) -> PyResult<()> {
    let level = level.unwrap_or("info");
    let filter = match EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(_) => EnvFilter::try_new(format!("{level},nusb=warn"))
            .map_err(|e| PyValueError::new_err(format!("log level '{level}': {e}")))?,
    };
    let writer = match path {
        Some(path) => BoxMakeWriter::new(Mutex::new(
            OpenOptions::new().create(true).append(true).open(path)?,
        )),
        None => BoxMakeWriter::new(io::stderr),
    };
    let handle = LOGGING.get_or_init(|| {
        let layer = fmt::layer()
            .with_target(false)
            .with_ansi(false)
            .with_writer(BoxMakeWriter::new(io::sink))
            .with_filter(EnvFilter::new("off"));
        let (layer, handle) = reload::Layer::new(layer);
        let _ = tracing_subscriber::registry().with(layer).try_init();
        handle
    });
    handle
        .modify(|layer| {
            *layer.filter_mut() = filter;
            *layer.inner_mut().writer_mut() = writer;
        })
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))
}

// ----- capabilities -----

/// What the scanner says it can do, projected down to what a caller needs to
/// place a scan. Grows as bindings turn up a real need for more of it
#[gen_stub_pyclass]
#[pyclass(name = "Capabilities", frozen, get_all, module = "nkscan")]
pub struct PyCapabilities {
    vendor: String,
    product: String,
    revision: String,
    model: Option<String>,
    x_dpi_range: (u16, u16),
    y_dpi_range: (u16, u16),
    optical_dpi: u16,

    // What follows is for a caller deciding which controls to offer. Every
    // field is read off the unit's own pages, so a control gated on one is
    // gated on what this scanner will actually accept
    /// Frames the loaded holder can hold, 0 where the unit publishes no table
    max_frames: u8,
    /// The thumbnail pass's resolution range, empty where there is no thumbnail
    thumbnail_dpi: (u16, u16),
    /// Focus positions the unit accepts
    focus_range: (u16, u16),
    /// Most readings of one line a pass may ask for. 1 where the unit reads a
    /// line one time, so a multi-sample control can be hidden
    max_samples: u8,
    /// How this unit finds frames: "published", "thumbnail", "perforation" or "address"
    framing: String,
    /// Whether a thumbnail pass happens at all, and so whether a caller can
    /// offer to keep it
    thumbnail: bool,
    /// The film format the loaded holder or adapter sets, as `discover_frames` takes it.
    /// `None` where it sets no format, or where the framing does not use a format
    film_format: Option<String>,
    /// The film formats to offer for the loaded holder or adapter. Empty where it sets the
    /// format, or where the framing does not use a format
    film_formats: Vec<String>,
    /// Whether the CCD can read its lines at once. False means a "superfine"
    /// control has nothing to switch
    multi_line: bool,
    /// Whether the unit can give the medium back on its own
    eject: bool,
    /// Whether the unit focuses itself
    autofocus: bool,
    /// Whether the unit runs an AE pass itself. False on every unit seen, so metering is host-side
    hardware_metering: bool,
    /// The reading modes this unit offers, by name
    interleavings: Vec<String>,
}

#[gen_stub_pymethods]
#[pymethods]
impl PyCapabilities {
    /// Whether this film type is metered with its channels held together
    ///
    /// The default a `lock_white_balance` control should start from. It follows
    /// the film rather than the scanner, so it is the same answer everywhere -
    /// it lives here because this is where a caller already looks
    #[staticmethod]
    fn locks_white_balance(film: &str) -> PyResult<bool> {
        Ok(Metering::locks_white_balance(film_from_name(film)?))
    }
}

/// Parse a film name. See `Film`'s `FromStr` for the names
fn film_from_name(film: &str) -> PyResult<Film> {
    film.parse().map_err(PyRuntimeError::new_err)
}

/// Parse a format name, as `discover_frames` takes it
fn format_from_name(format: Option<&str>) -> PyResult<Option<FilmFormat>> {
    format
        .map(str::parse)
        .transpose()
        .map_err(pyo3::exceptions::PyValueError::new_err)
}

/// The metering `scan_frame` and `meter_frame` run, from their arguments
fn metering_from(
    film: Option<&str>,
    format: Option<&str>,
    base_density: Option<(f64, f64, f64)>,
    lock_white_balance: Option<bool>,
    meter_area: Option<(f64, f64, f64, f64)>,
) -> PyResult<Metering> {
    let mut metering = Metering::new(film.map(film_from_name).transpose()?.unwrap_or_default());
    metering.format = format_from_name(format)?;
    metering.base_density = base_density.map(|(r, g, b)| [r, g, b]);
    if let Some(lock) = lock_white_balance {
        metering.lock_white_balance = lock;
    }
    if let Some((top, left, bottom, right)) = meter_area {
        metering.area = Area::Custom {
            top,
            left,
            bottom,
            right,
        };
        metering
            .area
            .check()
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
    }
    Ok(metering)
}

// ----- focus -----

/// Parse the `focus` argument of `scan_frame` and `focus_frame`
///
/// - `None` or "auto": the unit focuses on the center of the frame.
/// - `(x, y)`: the unit focuses on this point. Each value is a fraction of the
///   frame size.
/// - An int: the lens moves to this position. The position must be in
///   `Capabilities.focus_range`.
/// - "hold": the lens does not move.
fn focus_from(focus: Option<&Bound<'_, PyAny>>) -> PyResult<Focus> {
    let Some(focus) = focus else {
        return Ok(Focus::default());
    };
    if let Ok(position) = focus.extract::<u16>() {
        return Ok(Focus::At(position));
    }
    if let Ok(at) = focus.extract::<(f32, f32)>() {
        return Ok(Focus::Auto { at, color: None });
    }
    match focus.extract::<String>() {
        Ok(name) if name.eq_ignore_ascii_case("auto") => Ok(Focus::default()),
        Ok(name) if name.eq_ignore_ascii_case("hold") => Ok(Focus::Hold),
        _ => Err(PyValueError::new_err(format!(
            "focus is \"auto\", \"hold\", a position, or an (x, y) point, not {focus}"
        ))),
    }
}

/// The name of a focus result, as `ScanResult.focused` gives it
fn focused_name(focused: Focused) -> String {
    match focused {
        Focused::Yes => "focused",
        Focused::NotReached => "not_reached",
        Focused::Skipped => "skipped",
    }
    .to_string()
}

impl From<&RustCapabilities> for PyCapabilities {
    fn from(caps: &RustCapabilities) -> Self {
        let framing = framing::Framing::choose(caps);
        // Only the framings that measure the frames need the format
        let measured = matches!(framing, Framing::Thumbnail | Framing::Perforation);
        Self {
            vendor: caps.identity.vendor.clone(),
            product: caps.identity.product.clone(),
            revision: caps.identity.revision.clone(),
            model: caps.identity.model().map(|m| m.name().to_string()),
            x_dpi_range: (
                caps.address.x_axis.dpi_range.start,
                caps.address.x_axis.dpi_range.last,
            ),
            y_dpi_range: (
                caps.address.y_axis.dpi_range.start,
                caps.address.y_axis.dpi_range.last,
            ),
            optical_dpi: caps.address.x_axis.optical_dpi,

            max_frames: caps.address.max_frames,
            thumbnail_dpi: (
                caps.address.thumbnail_resolution.start,
                caps.address.thumbnail_resolution.last,
            ),
            focus_range: (
                caps.address.focus_range.start,
                caps.address.focus_range.last,
            ),
            // 2-10 byte 43: a unit that does not offer the mode reads a line
            // once, and refuses a window that asks for more
            max_samples: match caps.set_window.mode.contains(ScanMode::MULTI_READING) {
                true => MAX_SAMPLES,
                false => 1,
            },
            framing: match framing {
                Framing::Published => "published",
                Framing::Thumbnail => "thumbnail",
                Framing::Perforation => "perforation",
                Framing::Address => "address",
            }
            .to_string(),
            thumbnail: framing.takes_thumbnail(caps),
            film_format: measured
                .then(|| FilmFormat::resolve(None, caps).ok())
                .flatten()
                .map(|f| f.to_string()),
            film_formats: match measured {
                true => FilmFormat::choices(caps)
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                false => Vec::new(),
            },
            multi_line: caps.reads_lines_at_once(),
            eject: caps.features.execute.supports(Op::Unload),
            autofocus: caps.features.execute.supports(Op::AutoFocus),
            hardware_metering: caps
                .set_window
                .kind
                .intersects(ScanKind::AE | ScanKind::AE_WB),
            interleavings: caps
                .set_window
                .interleaving
                .iter_names()
                .map(|(n, _)| n.to_ascii_lowercase())
                .collect(),
        }
    }
}

// ----- a finished scan -----

/// What one frame's scan produced
#[gen_stub_pyclass]
#[pyclass(name = "ScanResult", frozen, get_all, module = "nkscan")]
pub struct PyScanResult {
    /// One array per captured channel, keyed by name ("red", "green", "blue", ...)
    colors: HashMap<String, Py<PyArray2<u16>>>,
    /// The infrared plane, where the recipe asked for it
    ir: Option<Py<PyArray2<u16>>>,
    dpi: u32,
    rows: usize,
    cols: usize,
    /// What the frame was exposed at, keyed the same way as `colors`
    exposures: HashMap<String, u32>,
    /// Pixels dust removal rebuilt, where asked for
    cleaned: Option<usize>,
    /// True if all blocks of the pass arrived. If this is false, the planes
    /// contain data only for the blocks in `blocks`
    complete: bool,
    /// The number of blocks of the pass that arrived
    blocks: usize,
    /// The focus result:
    ///
    /// - "focused": the unit reached focus, or the lens moved to the position.
    /// - "not_reached": autofocus did not reach focus. The scan continued at
    ///   the last lens position.
    /// - "skipped": `focus` was "hold", so the lens did not move.
    focused: String,
    /// The lens position during the pass. `None` if the unit does not report it
    focus_position: Option<u16>,
}

fn channel_name(id: u8) -> String {
    format!("{:?}", Channel::from(id)).to_lowercase()
}

/// One plane, zero-copy, as a 2D numpy array
fn plane_to_numpy<T: numpy::Element>(
    py: Python<'_>,
    plane: Vec<T>,
    rows: usize,
    cols: usize,
) -> Py<PyArray2<T>> {
    plane
        .into_pyarray(py)
        .reshape([rows, cols])
        .expect("plane is rows * cols long")
        .unbind()
}

/// Zero-copy numpy arrays for `samples`, keyed by channel name, using `ids` (in `samples`'
/// plane order) to name them
fn colors_to_numpy(
    py: Python<'_>,
    ids: &[u8],
    samples: Vec<Vec<u16>>,
    rows: usize,
    cols: usize,
) -> HashMap<String, Py<PyArray2<u16>>> {
    ids.iter()
        .zip(samples)
        .map(|(&id, plane)| (channel_name(id), plane_to_numpy(py, plane, rows, cols)))
        .collect()
}

/// What discovery found
#[gen_stub_pyclass]
#[pyclass(name = "Discovery", frozen, get_all, module = "nkscan")]
pub struct PyDiscovery {
    frames: Vec<(u32, u32, u32, u32)>,
    /// One array per channel, keyed the way `ScanResult.colors` is;
    /// `None` where discovery takes no thumbnail pass, see `Capabilities.thumbnail`.
    /// On a unit that counts perforations, this is the resampled thumbnail
    thumbnail: Option<HashMap<String, Py<PyArray2<u16>>>>,
    /// Feed addresses one column of `thumbnail` spans
    ///
    /// Use this to put a rectangle drawn on the thumbnail onto the film, so the
    /// rectangle previewed is the rectangle scanned. Do not compute it as
    /// `optical_dpi / thumbnail_dpi`: the film does not keep to the thumbnail
    /// resolution the unit reports, and the error accumulates along the strip.
    /// `None` without a thumbnail, and on a unit that counts perforations
    addresses_per_column: Option<f64>,
    /// The feed address of each column of `thumbnail`. The addresses never decrease
    ///
    /// The columns of a frame start at the first column at or after its top. They stop before
    /// the first column at or after its bottom. `None` without a thumbnail, or where no
    /// thumbnail line has a perforation record
    column_addresses: Option<Vec<u32>>,
    /// The X address of each row of `thumbnail`. The addresses decrease
    ///
    /// Use this with `column_addresses` to find a frame on the thumbnail. On a
    /// holder with more than one strip the thumbnail shows all strips, and the
    /// strips are at different X addresses. `None` without a thumbnail
    row_addresses: Option<Vec<u32>>,
    /// The quality of the fallback frame fit; `None` where Nikon Scan's search found the frames
    contrast: Option<f32>,
    /// True if all blocks of the thumbnail pass arrived. `None` if there is no
    /// thumbnail
    thumbnail_complete: Option<bool>,
    /// The number of blocks of the thumbnail pass that arrived. `None` if there
    /// is no thumbnail
    thumbnail_blocks: Option<usize>,
    /// The film base density off the thumbnail, for `scan_frame`. `None` without a
    /// thumbnail, and on a unit with holders, where `scan_frame` uses the default
    base_density: Option<(f64, f64, f64)>,
    /// This discovery as bytes, for `Session.resume_frames` in a later session
    cache: Py<PyBytes>,
}

impl PyDiscovery {
    fn new(
        py: Python<'_>,
        discovery: framing::Discovery,
        samples: Samples,
        cache: Vec<u8>,
    ) -> Self {
        let thumbnail = discovery.thumbnail.as_ref().map(|pass| {
            let ids: Vec<u8> = pass.layout.colors().collect();
            colors_to_numpy(py, &ids, samples.colors, pass.rows, pass.cols)
        });
        Self {
            frames: discovery
                .frames
                .iter()
                .map(|r| (r.top, r.left, r.bottom, r.right))
                .collect(),
            thumbnail,
            addresses_per_column: discovery.line_pitch.map(|p| p.addresses_per_column()),
            column_addresses: discovery.column_addresses,
            row_addresses: discovery.row_addresses,
            contrast: discovery.contrast,
            thumbnail_complete: discovery.thumbnail.as_ref().map(|p| p.complete),
            thumbnail_blocks: discovery.thumbnail.as_ref().map(|p| p.blocks),
            base_density: discovery.base_density.map(|[r, g, b]| (r, g, b)),
            cache: PyBytes::new(py, &cache).unbind(),
        }
    }
}

// ----- a session -----

/// An open, exclusive hold of a scanner
#[gen_stub_pyclass]
#[pyclass(name = "Session", module = "nkscan")]
pub struct PySession(Mutex<Option<RustSession>>);

impl PySession {
    fn with<T>(&self, f: impl FnOnce(&mut RustSession) -> Result<T, Error>) -> PyResult<T> {
        let mut guard = match self.0.lock() {
            Ok(guard) => guard,
            // After a panic, the session state is unknown. Close the session to release the unit.
            Err(poisoned) => {
                self.0.clear_poison();
                let mut guard = poisoned.into_inner();
                *guard = None;
                return Err(ScannerError::new_err(
                    "session is closed: an earlier call on it panicked",
                ));
            }
        };
        let session = guard.as_mut().ok_or_else(closed)?;
        Ok(f(session)?)
    }
}

fn open_session(transport: Box<dyn Transport>) -> Result<PySession, Error> {
    let session = block_on(RustSession::open(transport))?;
    Ok(PySession(Mutex::new(Some(session))))
}

#[gen_stub_pymethods]
#[pymethods]
impl PySession {
    /// Start a session against whatever `list_devices` reports at this `location`
    #[new]
    fn new(py: Python<'_>, location: &str) -> PyResult<Self> {
        let location = location.to_string();
        py.detach(move || {
            let (_, transport) =
                block_on(device::Selector::Location(location).open()).map_err(|e| match e {
                    device::SelectError::Open(e) => PyErr::from(e),
                    e => DeviceNotFound::new_err(e.to_string()),
                })?;
            open_session(transport).map_err(PyErr::from)
        })
    }

    /// Start a session against `device`
    #[staticmethod]
    fn open(py: Python<'_>, device: &PyDevice) -> PyResult<Self> {
        let dev = device.0.clone();
        py.detach(move || open_session(block_on(dev.open())?))
            .map_err(PyErr::from)
    }

    /// What the scanner says it can do
    #[getter]
    fn capabilities(&self) -> PyResult<PyCapabilities> {
        self.with(|s| Ok(PyCapabilities::from(s.capabilities())))
    }

    /// Whether a holder is loaded
    fn media_loaded(&self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.with(|s| block_on(s.media_loaded())))
    }

    /// Put the unit in the state a scan expects
    fn stage(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.with(|s| block_on(s.stage())))
    }

    /// Give back whatever is loaded, answering whether the unit did anything
    fn eject(&self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.with(|s| block_on(s.eject())))
    }

    /// Take in whatever the adapter has waiting, answering whether anything came
    fn load(&self, py: Python<'_>) -> PyResult<bool> {
        py.detach(|| self.with(|s| block_on(s.load())))
    }

    /// Measure the shading correction again, as the Calibrate button of Nikon Scan does
    ///
    /// Use this if scans show bands after the unit is on for a long time. It can take 2 minutes.
    /// Raises `MediaError` if film or a holder is loaded
    fn calibrate(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| self.with(|s| block_on(s.calibrate())))
    }

    /// Find every frame on whatever is loaded
    ///
    /// `format` is one of "135", "half", "IX240", "16", "645", "66", "67",
    /// "68", "69", or a custom frame length in mm as a string (e.g. "56").
    /// Only asked for by the two of four discovery mechanisms that need a
    /// thumbnail pass to find frames, and even there only where the loaded
    /// holder does not fix or narrow it by itself, so it can usually be left
    /// `None`. `film` ("positive", "slide", "negative", "kodachrome" or
    /// "mono", default positive) sets the thumbnail exposure.
    /// `Discovery.thumbnail`, where the mechanism took one, is what a caller
    /// wanting to nudge `Discovery.frames` by hand shows the operator: a
    /// rectangle handed to `scan_frame` needs no match in it, so a nudged one
    /// works the same as a detected one, just slower if the stage has to home
    /// first to reach it
    #[pyo3(signature = (format=None, film=None, progress=None, live=None))]
    fn discover_frames(
        &self,
        py: Python<'_>,
        format: Option<&str>,
        film: Option<&str>,
        progress: Option<Py<PyAny>>,
        live: Option<Py<PyAny>>,
    ) -> PyResult<PyDiscovery> {
        let format = format_from_name(format)?;
        let film = film.map(film_from_name).transpose()?.unwrap_or_default();

        let (discovery, samples, cache) = py.detach(move || {
            self.with(|session| {
                let mut samples = Samples::default();
                // the thumbnail pass's colour channels, in the order the
                // decoder lays their planes out; empty where the unit has no
                // thumbnail pass to show
                let live_ids: Vec<u8> = crate::scan::thumbnail::windows(session.capabilities())
                    .map(|windows| {
                        windows
                            .iter()
                            .map(|w| w.id)
                            .filter(|&id| Channel::from(id).is_color())
                            .collect()
                    })
                    .unwrap_or_default();
                let mut seen = 0usize;
                let discovery = block_on(framing::discover_with(
                    session,
                    format,
                    film,
                    &mut samples,
                    |p, s| report_live(&progress, &live, &live_ids, &mut seen, "discover", 0, p, s),
                ))?;
                let cache = discovery.to_bytes(session.capabilities(), film, format, &samples)?;
                Ok((discovery, samples, cache))
            })
        })?;
        Ok(PyDiscovery::new(py, discovery, samples, cache))
    }

    /// Use a `Discovery.cache` from an earlier session, if the film did not change since
    ///
    /// Returns `None` if the cache is for a different unit, adapter, film or format,
    /// or if the medium changed. Then call `discover_frames`. `format` and `film`
    /// are the arguments that `discover_frames` got
    #[pyo3(signature = (cache, format=None, film=None))]
    fn resume_frames(
        &self,
        py: Python<'_>,
        cache: &Bound<'_, PyBytes>,
        format: Option<&str>,
        film: Option<&str>,
    ) -> PyResult<Option<PyDiscovery>> {
        let format = format_from_name(format)?;
        let film = film.map(film_from_name).transpose()?.unwrap_or_default();
        let cache = cache.as_bytes().to_vec();
        let resumed = py.detach(move || {
            self.with(|session| {
                let mut samples = Samples::default();
                let resumed = block_on(scan::cache::resume(
                    session,
                    &cache,
                    film,
                    format,
                    &mut samples,
                ))?;
                Ok(resumed.map(|discovery| (discovery, samples, cache)))
            })
        })?;
        Ok(resumed
            .map(|(discovery, samples, cache)| PyDiscovery::new(py, discovery, samples, cache)))
    }

    /// The number of times the unit reported that the medium may have changed (`28h-00h`)
    ///
    /// The unit reports a change one time, to the next command. Thus a session that opens after a change counts it at open
    #[getter]
    fn medium_changes(&self) -> PyResult<u32> {
        self.with(|s| Ok(s.medium_changes()))
    }

    /// Focus, meter, take the pass over `frame`, and optionally clean it
    ///
    /// `frame` is `(top, left, bottom, right)`, one of `discover_frames`'s, or one
    /// of them moved or cropped. The pass is that rectangle at both ends. On a unit
    /// that positions the film by its own frame table, the rectangle is put in that
    /// table first, so a moved or cropped one reaches the film it asks for.
    /// `exposures`, keyed the way `ScanResult.exposures` is, reuses an exposure
    /// already decided rather than metering this frame fresh. `focus` is the
    /// same as for `focus_frame`. Use "hold" to scan at the focus that
    /// `focus_frame` set.
    ///
    /// `film` and `format` are as for `discover_frames`, and `base_density` is
    /// `Discovery.base_density`. `lock_white_balance` defaults to
    /// `Capabilities.locks_white_balance(film)`
    ///
    /// `meter_area` is the part of `frame` to meter the visible channels on:
    /// `(top, left, bottom, right)` in fractions of `frame`, with the same axes.
    /// `None` uses the native area, which is Nikon Scan's
    ///
    /// `deband` removes the bands that the CCD rows can leave in a multi-line
    /// scan. It does not change a single-line scan
    ///
    /// `live` is called while the scan pass fills, instead of being handed only
    /// the finished frame: `live(columns, cols, bands)` where `columns` is how
    /// many of the pass's `cols` feed columns are whole and `bands` is a dict of
    /// the color planes that arrived since the last call, shaped `(rows, new
    /// columns)` and keyed the way `ScanResult.colors` is. The rows are those of
    /// the pass, so a band is `(rows, columns - previous columns)` and the whole
    /// frame will be `(rows, cols)` when the pass ends. It runs on the
    /// decoding thread like `progress`, so keep it quick, and returning `False`
    /// cancels the pass as `progress` does. The metering passes do not call it
    /// and the infrared plane is not carried: a band is raw, un-debanded,
    /// un-cleaned samples
    #[pyo3(signature = (
        frame,
        dpi=None,
        samples=1,
        superfine=false,
        infrared=false,
        clean=false,
        film=None,
        format=None,
        base_density=None,
        lock_white_balance=None,
        exposures=None,
        focus=None,
        progress=None,
        meter_area=None,
        deband=true,
        live=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn scan_frame(
        &self,
        py: Python<'_>,
        frame: (u32, u32, u32, u32),
        dpi: Option<u16>,
        samples: u8,
        superfine: bool,
        infrared: bool,
        clean: bool,
        film: Option<&str>,
        format: Option<&str>,
        base_density: Option<(f64, f64, f64)>,
        lock_white_balance: Option<bool>,
        exposures: Option<HashMap<String, u32>>,
        #[gen_stub(override_type(type_repr = "typing.Optional[typing.Union[builtins.int, tuple[builtins.float, builtins.float], typing.Literal['auto', 'hold']]]", imports = ("builtins", "typing")))]
        focus: Option<Bound<'_, PyAny>>,
        progress: Option<Py<PyAny>>,
        meter_area: Option<(f64, f64, f64, f64)>,
        deband: bool,
        live: Option<Py<PyAny>>,
    ) -> PyResult<PyScanResult> {
        let focus = focus_from(focus.as_ref())?;
        let frame = rect(frame);
        let metering = metering_from(film, format, base_density, lock_white_balance, meter_area)?;
        let locked = exposures.map(|by_name| {
            let mut e = Exposures::default();
            for (name, value) in by_name {
                e.set(channel_from_name(&name), value);
            }
            e
        });

        py.detach(move || {
            self.with(|session| {
                let recipe = Recipe::new(
                    session.capabilities(),
                    dpi,
                    samples,
                    superfine,
                    infrared || clean,
                );
                recipe.supported(session.capabilities())?;

                // The channels the scan pass will carry, in the order the
                // decoder lays their planes out: the windows `scan_frame_with`
                // is about to build, without moving anything
                let live_ids: Vec<u8> = recipe
                    .windows(session.capabilities(), frame)?
                    .iter()
                    .map(|w| w.id)
                    .filter(|&id| Channel::from(id).is_color())
                    .collect();

                let mut buf = Samples::default();
                let options = frame::Options {
                    exposures: locked.as_ref(),
                    metering,
                    deband,
                    clean,
                    focus,
                };
                let mut seen = 0usize;
                let scanned = block_on(frame::scan_frame_with(
                    session,
                    &recipe,
                    frame,
                    options,
                    &mut buf,
                    |phase, p, s| match phase {
                        Phase::Meter(pass) => {
                            report_live(&progress, &live, &live_ids, &mut seen, "meter", pass, p, s)
                        }
                        Phase::Scan => {
                            report_live(&progress, &live, &live_ids, &mut seen, "scan", 0, p, s)
                        }
                    },
                ))?;

                let ids: Vec<u8> = scanned.pass.layout.colors().collect();
                let (rows, cols) = (scanned.pass.rows, scanned.pass.cols);

                Python::attach(|py| {
                    let colors = colors_to_numpy(py, &ids, buf.colors, rows, cols);
                    let ir = buf.ir.map(|plane| plane_to_numpy(py, plane, rows, cols));
                    let exposures = scanned
                        .exposures
                        .iter()
                        .map(|(c, e)| (channel_name(c.id()), e))
                        .collect();

                    Ok(PyScanResult {
                        colors,
                        ir,
                        dpi: scanned.pass.layout.dpi,
                        rows,
                        cols,
                        exposures,
                        cleaned: scanned.cleaned,
                        complete: scanned.pass.complete,
                        blocks: scanned.pass.blocks,
                        focused: focused_name(scanned.focused),
                        focus_position: scanned.focus_position,
                    })
                })
            })
        })
    }

    /// Meter `frame` and answer the exposures `scan_frame` would scan it at
    ///
    /// The metering `scan_frame` runs when it is not handed `exposures`, without
    /// the pass after it. Handing the result to `scan_frame` exposes any frame
    /// the way this one would be. `infrared` meters for a scan that takes the
    /// infrared plane or cleans, so the result carries that channel too.
    /// `film`, `format`, `base_density`, `lock_white_balance` and `meter_area`
    /// are `scan_frame`'s
    #[pyo3(signature = (
        frame,
        infrared=false,
        film=None,
        format=None,
        base_density=None,
        lock_white_balance=None,
        progress=None,
        meter_area=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn meter_frame(
        &self,
        py: Python<'_>,
        frame: (u32, u32, u32, u32),
        infrared: bool,
        film: Option<&str>,
        format: Option<&str>,
        base_density: Option<(f64, f64, f64)>,
        lock_white_balance: Option<bool>,
        progress: Option<Py<PyAny>>,
        meter_area: Option<(f64, f64, f64, f64)>,
    ) -> PyResult<HashMap<String, u32>> {
        let frame = rect(frame);
        let metering = metering_from(film, format, base_density, lock_white_balance, meter_area)?;

        py.detach(move || {
            self.with(|session| {
                // Metering takes its own resolution and reading mode from the
                // recipe's `metering`, so only the channels matter here
                let recipe = Recipe::new(session.capabilities(), None, 1, false, infrared);
                let exposures = block_on(frame::meter_frame_with(
                    session,
                    &recipe,
                    frame,
                    &metering,
                    |pass, p, _| report(&progress, "meter", pass, p),
                ))?;
                Ok(exposures
                    .iter()
                    .map(|(c, e)| (channel_name(c.id()), e))
                    .collect())
            })
        })
    }

    /// Focus on `frame` without metering or scanning it
    ///
    /// Returns the focus result and the lens position, with the same values as
    /// `ScanResult.focused` and `ScanResult.focus_position`.
    ///
    /// `focus` is one of:
    ///
    /// - `None` or "auto": the unit focuses on the center of the frame.
    /// - `(x, y)`: the unit focuses on this point. Each value is a fraction of
    ///   the frame size.
    /// - An int: the lens moves to this position. The position must be in
    ///   `Capabilities.focus_range`.
    /// - "hold": the lens does not move.
    ///
    /// To scan at this focus, call `scan_frame` with `focus="hold"`
    #[pyo3(signature = (frame, focus=None))]
    fn focus_frame(
        &self,
        py: Python<'_>,
        frame: (u32, u32, u32, u32),
        #[gen_stub(override_type(type_repr = "typing.Optional[typing.Union[builtins.int, tuple[builtins.float, builtins.float], typing.Literal['auto', 'hold']]]", imports = ("builtins", "typing")))]
        focus: Option<Bound<'_, PyAny>>,
    ) -> PyResult<(String, Option<u16>)> {
        let focus = focus_from(focus.as_ref())?;
        let frame = rect(frame);
        let (focused, position) = py.detach(move || {
            self.with(|session| block_on(frame::focus_frame(session, frame, focus)))
        })?;
        Ok((focused_name(focused), position))
    }

    /// Autofocus on the point `(x, y)`, in frame addresses
    ///
    /// The point must be in one of the unit's frames. `color` selects the
    /// channel to focus on. Not all units can focus on one channel. If the unit
    /// does not reach focus, this raises `ScannerError`. `focus_frame` does not
    /// raise in that case
    #[pyo3(signature = (x, y, color=None))]
    fn autofocus(&self, py: Python<'_>, x: u32, y: u32, color: Option<u8>) -> PyResult<()> {
        py.detach(|| self.with(|s| block_on(s.autofocus(x, y, color))))
    }

    /// Move the lens to `position`. The position must be in
    /// `Capabilities.focus_range`
    fn focus_to(&self, py: Python<'_>, position: u16) -> PyResult<()> {
        py.detach(|| self.with(|s| block_on(s.focus_to(position))))
    }

    /// The current lens position, in the units that `focus_to` uses
    fn focus_position(&self, py: Python<'_>) -> PyResult<u16> {
        py.detach(|| self.with(|s| block_on(s.focus_position())))
    }

    /// Nikon's ICC profile for this unit and `film`, as the bytes of the .icc
    /// file
    ///
    /// `film` is "positive", "slide", "negative", "kodachrome" or "mono".
    /// Returns `None` if Nikon Scan has no profile for this unit and film
    fn nikon_profile(&self, film: &str) -> PyResult<Option<Cow<'static, [u8]>>> {
        let film = film_from_name(film)?;
        self.with(|s| Ok(profile::nikon(&s.capabilities().identity, film).map(Cow::Borrowed)))
    }

    /// Drop the hold on the scanner. A closed session refuses every other method
    fn close(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.0.clear_poison();
    }

    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&self, _args: &Bound<'_, pyo3::types::PyTuple>) {
        self.close();
    }
}

/// Report progress on `on`, if there is one, throttled to roughly 10 updates a
/// second, and translate a `False` return into a cancel
fn report(on: &Option<Py<PyAny>>, phase: &str, pass: usize, p: Progress) -> ControlFlow<()> {
    let Some(on) = on else {
        return ControlFlow::Continue(());
    };
    Python::attach(|py| {
        let Ok(result) = on.call1(py, (phase, pass, p.bytes, p.total)) else {
            return ControlFlow::Continue(());
        };
        match result.extract::<bool>(py) {
            Ok(false) => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        }
    })
}

/// [`report`], and hand `live` the color columns that have arrived since the last
/// call
///
/// `seen` is how many columns the last call carried, which is what turns the
/// buffer `scanner` has filled so far into a band of new ones. The planes are
/// copied out of the buffer: what `on` is given has to outlive the callback, and
/// the buffer is being written again by the time the next chunk lands
fn report_live(
    on: &Option<Py<PyAny>>,
    live: &Option<Py<PyAny>>,
    ids: &[u8],
    seen: &mut usize,
    phase: &str,
    pass: usize,
    p: Progress,
    samples: &Samples,
) -> ControlFlow<()> {
    let flow = report(on, phase, pass, p);
    let Some(live) = live else {
        return flow;
    };
    // the thumbnail pass carries colour planes too and is a picture the window
    // shows filling; metering carries no picture worth showing
    if phase != "scan" && phase != "discover" {
        return flow;
    }
    if ids.is_empty() {
        return flow;
    }
    let (rows, cols) = (p.rows, p.cols);
    let last = p.columns.min(cols);
    if last <= *seen {
        return flow;
    }
    let first = *seen;
    *seen = last;
    let width = last - first;

    let bands: Vec<Vec<u16>> = samples
        .colors
        .iter()
        .map(|plane| {
            let mut band = Vec::with_capacity(rows * width);
            for y in 0..rows {
                band.extend_from_slice(&plane[y * cols + first..y * cols + last]);
            }
            band
        })
        .collect();

    let cancelled = Python::attach(|py| {
        let bands: HashMap<String, Py<PyArray2<u16>>> = ids
            .iter()
            .zip(bands)
            .map(|(&id, band)| (channel_name(id), plane_to_numpy(py, band, rows, width)))
            .collect();
        let Ok(result) = live.call1(py, (last, cols, bands)) else {
            return false;
        };
        matches!(result.extract::<bool>(py), Ok(false))
    });
    match cancelled {
        true => ControlFlow::Break(()),
        false => flow,
    }
}

/// Convert a frame argument, `(top, left, bottom, right)`, to a `Rect`
fn rect((top, left, bottom, right): (u32, u32, u32, u32)) -> Rect {
    Rect {
        top,
        left,
        bottom,
        right,
    }
}

/// The channel a `scan_frame`/`ScanResult` name refers to
fn channel_from_name(name: &str) -> Channel {
    match name.to_lowercase().as_str() {
        "red" => Channel::Red,
        "green" => Channel::Green,
        "blue" => Channel::Blue,
        "infrared" => Channel::Infrared,
        "neutralgray" => Channel::NeutralGray,
        _ => Channel::Default,
    }
}

// ----- dust removal -----

/// Every constant of dust removal. A new one has the values that `scan_frame(clean=True)` uses
#[gen_stub_pymethods]
#[pymethods]
impl dust::Settings {
    /// `model` is `Capabilities.model`. `None`, or a name that is not known, uses the
    /// LS-9000 constants. `film` is as for `scan_frame`, and `dpi` is `ScanResult.dpi`.
    /// `quality` is "normal" or "fine", the two ICE settings of Nikon Scan
    #[new]
    #[pyo3(signature = (model, dpi, film=None, quality="normal"))]
    fn py_new(model: Option<&str>, dpi: u32, film: Option<&str>, quality: &str) -> PyResult<Self> {
        let quality = match quality {
            "normal" => dust::Quality::Normal,
            "fine" => dust::Quality::Fine,
            other => {
                return Err(PyValueError::new_err(format!(
                    "quality is 'normal' or 'fine', not '{other}'"
                )));
            }
        };
        let model = model.and_then(Model::from_product);
        let opts = dust::Options {
            model: model.map(dust::Model::from).unwrap_or_default(),
            quality,
            dpi,
        };
        let film = film.map(film_from_name).transpose()?.unwrap_or_default();
        Ok(Self::new(&opts, film))
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl dust::Calibration {
    #[new]
    fn py_new(c: f32, ir_ref: f32) -> Self {
        Self { c, ir_ref }
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }
}

/// What `clean_dust` produced
#[gen_stub_pyclass]
#[pyclass(name = "CleanResult", frozen, module = "nkscan")]
pub struct PyCleanResult {
    /// The cleaned planes, keyed the way `ScanResult.colors` is
    #[pyo3(get)]
    colors: HashMap<String, Py<PyArray2<u16>>>,
    mask: Py<PyArray2<bool>>,
    /// The number of pixels that dust removal rebuilt
    #[pyo3(get)]
    cleaned: usize,
    /// The calibration that it used. Give it to a later call to skip the measurement
    #[pyo3(get)]
    calibration: dust::Calibration,
}

#[gen_stub_pymethods]
#[pymethods]
impl PyCleanResult {
    /// True at each pixel that dust removal rebuilt
    // The stub generator has no type for a bool array
    #[getter]
    #[gen_stub(override_return_type(type_repr = "numpy.typing.NDArray[numpy.bool_]", imports = ("numpy", "numpy.typing")))]
    fn mask(&self, py: Python<'_>) -> Py<PyArray2<bool>> {
        self.mask.clone_ref(py)
    }
}

/// The samples of a plane in row order, borrowed where they already are
fn samples_of<'a>(plane: &'a PyReadonlyArray2<'_, u16>) -> Cow<'a, [u16]> {
    match plane.is_c_contiguous() {
        true => Cow::Borrowed(plane.as_slice().expect("contiguous")),
        false => Cow::Owned(plane.as_array().iter().copied().collect()),
    }
}

/// Remove dust and scratches from `colors` with the infrared plane `ir`
///
/// `colors` has the planes "red", "green" and "blue", and does not change. With the
/// `DustSettings` of the scan, the result has the same bytes as `scan_frame(clean=True)`.
/// For that, give it the full frame as it scanned: a crop, a rotation or another
/// change to the samples changes the result.
///
/// `calibration` is measured off the frame where it is `None`. Measure it again after
/// a change to `clear_level`, `leakage_limit` or `default_leakage`
#[gen_stub_pyfunction]
#[pyfunction]
#[pyo3(signature = (colors, ir, settings, calibration=None))]
fn clean_dust(
    py: Python<'_>,
    colors: HashMap<String, PyReadonlyArray2<'_, u16>>,
    ir: PyReadonlyArray2<'_, u16>,
    settings: &dust::Settings,
    calibration: Option<dust::Calibration>,
) -> PyResult<PyCleanResult> {
    settings.check().map_err(PyValueError::new_err)?;
    if calibration.is_some_and(|cal| cal.c.abs() >= 1.0 || !(cal.c + cal.ir_ref).is_finite()) {
        return Err(PyValueError::new_err(
            "calibration needs a finite ir_ref and c between -1 and 1",
        ));
    }
    let (rows, cols) = (ir.shape()[0], ir.shape()[1]);
    // Pixel indices are 32-bit
    if rows * cols > u32::MAX as usize {
        return Err(PyValueError::new_err("the frame has too many pixels"));
    }
    let plane = |name: &str| {
        let plane = colors
            .get(name)
            .ok_or_else(|| PyValueError::new_err(format!("colors has no '{name}' plane")))?;
        match plane.shape() == ir.shape() {
            true => Ok(samples_of(plane)),
            false => Err(PyValueError::new_err(format!(
                "the {name} plane is {:?} and the infrared plane is {:?}",
                plane.shape(),
                ir.shape()
            ))),
        }
    };
    let (red, green, blue) = (plane("red")?, plane("green")?, plane("blue")?);
    let ir = samples_of(&ir);
    let settings = settings.clone();

    let (planes, mask, cleaned, calibration) = py.detach(|| {
        let calibration = calibration
            .or_else(|| dust::calibrate_frame(&red, &ir, rows, cols, &settings))
            .ok_or_else(|| Error::Unsupported {
                op: "clean",
                reason: "no clear film in this frame to calibrate against".into(),
            })?;
        let mut mask = vec![false; ir.len()];
        let (mut r, mut g, mut b) = (red.into_owned(), green.into_owned(), blue.into_owned());
        let cleaned = dust::clean(
            [&mut r, &mut g, &mut b],
            &ir,
            &calibration,
            rows,
            cols,
            &settings,
            Some(&mut mask),
        );
        Ok::<_, Error>(([r, g, b], mask, cleaned, calibration))
    })?;

    Ok(PyCleanResult {
        colors: ["red", "green", "blue"]
            .into_iter()
            .zip(planes)
            .map(|(name, plane)| (name.to_owned(), plane_to_numpy(py, plane, rows, cols)))
            .collect(),
        mask: plane_to_numpy(py, mask, rows, cols),
        cleaned,
        calibration,
    })
}

// ----- the module -----

#[pymodule]
#[pyo3(name = "nkscan")]
fn nkscan_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyDevice>()?;
    m.add_class::<PyCapabilities>()?;
    m.add_class::<PySession>()?;
    m.add_class::<PyScanResult>()?;
    m.add_class::<PyDiscovery>()?;
    m.add_class::<dust::Settings>()?;
    m.add_class::<dust::Calibration>()?;
    m.add_class::<PyCleanResult>()?;
    m.add_function(wrap_pyfunction!(clean_dust, m)?)?;
    m.add_function(wrap_pyfunction!(list_devices, m)?)?;
    m.add_function(wrap_pyfunction!(init_logging, m)?)?;

    let py = m.py();
    m.add("ScannerError", py.get_type::<ScannerError>())?;
    m.add("TransientError", py.get_type::<TransientError>())?;
    m.add("TransportError", py.get_type::<TransportError>())?;
    m.add("DeviceBusy", py.get_type::<DeviceBusy>())?;
    m.add("DeviceNotFound", py.get_type::<DeviceNotFound>())?;
    m.add("MediaError", py.get_type::<MediaError>())?;
    m.add("UnsupportedError", py.get_type::<UnsupportedError>())?;
    m.add("ScanCancelled", py.get_type::<ScanCancelled>())?;
    Ok(())
}

define_stub_info_gatherer!(stub_info);
