//! An open, exclusive hold of a scanner
//!
//! Ties [`transport`] to [`protocol`](crate::protocol): holds
//! the state that outlives a single command, wraps each CDB in the invariants
//! its section imposes, and absorbs the retry and polling semantics. Deciding
//! what a scan should do belongs above this.

pub mod autoexpose;
pub mod data;
pub mod focus;
pub mod image;
pub mod probe;
pub mod scan;
pub mod window;

use crate::time::{Instant, sleep};
use crate::{
    error::Error,
    protocol::{
        caps::{Capabilities, frames::Frames},
        cdbs::{
            Abort, ModeSelect, ModeSense, PageControl, ReleaseUnit, ReserveUnit, TestUnitReady,
        },
        curves::Curves,
        data::{CooperativeAction, FrameTable, Op, Operation},
        mode,
        sense::{
            Activity, Change, Coop, Failure, Fault, Intervention, Outcome, Refusal, interpret,
        },
    },
    transport::{self, Completion, Data, Transport},
};
use std::sync::Arc;
use std::{io, time::Duration};
use tracing::*;

pub struct Session {
    caps: Capabilities,
    transport: Box<dyn Transport>,
    /// What a step of a window coordinate is currently worth
    divisor: u16,
    /// The frame table that windowing uses
    frames: Option<FrameTable>,
    /// CCD row response curves, read once in the preamble
    curves: Option<Arc<Curves>>,
    /// Whether we hold the unit, so [`Drop`] only releases what it took
    reserved: bool,
    /// A pass that was dropped unread and is not stopped yet. Only a browser build sets this
    unread: Option<image::Unread>,
    /// The number of `28h-00h` unit attentions this session received
    medium_changes: u32,
}

/// What a command that asks the unit something, rather than moves anything,
/// gets. A busy unit can leave a phase check unanswered for seconds at a time
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait before asking a busy unit again
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How often to ask a unit that failed to start whether it has started again
const RESTART_INTERVAL: Duration = Duration::from_secs(1);

/// A unit that keeps asking is not going to start, so cap the re-issues
///
/// It asks for one job at a time and walks a list of them: a 666 dpi multi-line
/// pass with three readings and infrared asked five times, one each for
/// averaging, registration and the CCD data, with two the sense calls 5. The cap
/// stops a unit that does not start. A unit that asks for the same job two
/// times in sequence is refused at once. A unit that asks for jobs in a cycle
/// stops at the cap
const MAX_COOPERATION: usize = 16;

/// Long enough for a full-length stage move
pub(crate) const MOVE_TIMEOUT: Duration = Duration::from_secs(180);

/// Nikon Scan says that the calibration takes 2 minutes, and this leaves a margin
const CALIBRATION_TIMEOUT: Duration = Duration::from_secs(300);

/// What one chunk of a pass already in flight gets
///
/// Reading the remainder off a cancelled pass has none of a first read's
/// waiting to do - the stage is already where it needs to be and the data is
/// either coming or it is not. Sized off the slowest pass observed, a thumbnail
/// at around 50 KiB/s, which puts a 128 KiB chunk under three seconds
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Long enough for a cold unit to warm its lamp and initialize
///
/// Nothing advertised bounds this: `Address` bytes 80,81 are the lamp warm-up
/// maximum, and both specs give them as 0
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(180);

/// A device raising unit attentions forever would spin on refresh, so cap those.
/// Polling needs no cap: it sleeps, and the deadline already bounds it
const MAX_CHANGES: usize = 16;

/// Run a session future from a `Drop` or the reader thread. Natively it is ready at the first poll
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    pollster::block_on(future)
}

/// A reply we could not make sense of
pub(crate) fn malformed(what: String) -> Error {
    Error::Transport(io::Error::new(io::ErrorKind::InvalidData, what).into())
}

impl Session {
    /// Start a new scanning session
    ///
    /// Pins the measurement unit divisor to the unit's maximum resolution, so
    /// every window coordinate is one pixel and agrees with the addresses and
    /// boundaries `Address` reports.
    pub async fn open(mut transport: Box<dyn Transport>) -> Result<Self, Error> {
        let caps = probe::capabilities(transport.as_mut()).await?;
        let divisor = caps.address.x_axis.dpi_range.last;
        let mut session = Self {
            transport,
            caps,
            divisor,
            reserved: false,
            frames: None,
            curves: None,
            unread: None,
            medium_changes: 0,
        };
        session.wait_for_start().await?;
        // Before RESERVE UNIT, not after: a scan the last program left open
        // refuses that too, and a refusal there is one nothing recovers from
        session.stop_stale_scan().await?;
        session.reserved = session.reserve().await?;
        session.set_units(divisor).await?;

        // The rest of the preamble drives the mechanism, so it waits until
        // there is something loaded to drive it against
        session.fetch_curves().await;
        match session.media_loaded().await? {
            true => session.stage().await?,
            false => debug!("nothing is loaded, so the mechanism is left alone"),
        }

        Ok(session)
    }

    /// Wait until the unit answers TEST UNIT READY
    ///
    /// INQUIRY answers while the unit is still initializing, so probing says
    /// nothing about readiness. Everything after this is a real command, and a
    /// cold unit would spend the whole of the first one's budget not ready.
    ///
    /// An empty unit answers this with no medium, which is a state to open
    /// in rather than a failure: the caller is the one who decides whether
    /// to wait for something to be loaded
    async fn wait_for_start(&mut self) -> Result<(), Error> {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            match self.test_unit_ready(READY_TIMEOUT).await {
                Ok(()) => return Ok(()),
                Err(Error::Media(Intervention::NoMedium)) => {
                    debug!("nothing is loaded");
                    return Ok(());
                }
                // A scan the last process holding the unit never read to the end
                // stays valid and refuses everything, TEST UNIT READY included,
                // until it is stopped. `abort()` is 2-13's unconditional stop, the
                // same recovery `stop_stale_scan` reaches for at this same
                // sense code, just against a command that can trip over it first
                Err(Error::Device(fault))
                    if matches!(*fault, Fault::Rejected(Refusal::OutOfSequence, _)) =>
                {
                    debug!("a scan was still valid from the last process, stopping it");
                    self.abort().await?;
                    return self.test_unit_ready(READY_TIMEOUT).await;
                }
                // A unit that fails to start reports 02h-04h-02h, then starts again by itself
                Err(Error::Device(fault))
                    if matches!(*fault, Fault::Reported(Failure::Mechanism, _))
                        && Instant::now() < deadline =>
                {
                    debug!(
                        ?fault,
                        "the unit did not start, waiting while it starts again"
                    );
                    sleep(RESTART_INTERVAL).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Whether a holder is loaded
    ///
    /// The frame page is the answer where the unit publishes one: it lists what
    /// is in the holder, and an empty one is an empty unit. Where it does not,
    /// the mechanism is asked instead, and answers `02h-3Ah-00h` with nothing
    /// in it.
    ///
    /// Read afresh either way rather than off what was cached at open, so this
    /// can be asked in a loop while somebody loads one. Nothing moves, which is
    /// the point: a scan drives the stage against film and has to know before
    /// it starts.
    pub async fn media_loaded(&mut self) -> Result<bool, Error> {
        if self.caps.frames.is_some() {
            let page = probe::vpd(self.transport.as_mut(), Frames::PAGE_CODE).await?;
            let frames = Frames::try_from(&page)?;
            let loaded = !frames.images.is_empty();
            self.caps.frames = Some(frames);
            return Ok(loaded);
        }
        // A holder going in is a mechanism move, and this is what a caller polls
        // while somebody feeds one - so the budget has to cover the draw-in, not
        // just an answer from an idle unit. `run` returns the moment the unit
        // stops reporting itself busy, so this is a ceiling rather than a wait
        match self.test_unit_ready(MOVE_TIMEOUT).await {
            Ok(()) => Ok(true),
            Err(Error::Media(Intervention::NoMedium)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Put the unit in the state a scan expects
    ///
    /// Re-establishes the window descriptors, which is what sets the infrared
    /// window's control byte, and parks the focus where it already is. Both move
    /// the mechanism, so this is not for an empty unit: [`open`](Self::open)
    /// runs it only when something is loaded, and a caller that waited for a
    /// holder runs it once one is.
    pub async fn stage(&mut self) -> Result<(), Error> {
        let held = self.windows().await?;
        let y_boundary = self.caps.address.y_axis.boundary;
        for w in &held {
            // The power-on descriptors describe the hardware maximum, not what
            // the adapter opening allows, so a Y size past the boundary is a
            // stale descriptor that can't be set. Skip it rather than warn
            if w.size.1 > y_boundary {
                debug!(id = w.id, size = w.size.1, "skipping stale power-on window");
                continue;
            }
            if let Err(e) = self.set_window(w).await {
                debug!(id = w.id, %e, "this window would not go back");
            }
        }
        if let Ok(at) = self.focus_position().await {
            match self.focus_to(at).await {
                Ok(()) => debug!(at, "staged the focus"),
                Err(e) => debug!(at, %e, "could not stage the focus"),
            }
        }
        Ok(())
    }

    /// Run a command that some units will not have, answering whether it ran
    ///
    /// `Err` stays `Err` for every refusal but the one named
    async fn tolerate(
        &mut self,
        cdb: &[u8],
        timeout: Duration,
        allowed: Refusal,
    ) -> Result<bool, Error> {
        match self.run(cdb, Data::None, timeout).await {
            Ok(_) => Ok(true),
            Err(Error::Device(fault)) if matches!(*fault, Fault::Rejected(refusal, _) if refusal == allowed) => {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Take the unit, so no other initiator can interleave with us
    ///
    /// Only SBP-2 has more than one initiator, but the 5000 documents the
    /// command too, in 2-4 and not in its own command list, so a unit that has
    /// never heard of it is not an error. Answers whether we got it
    async fn reserve(&mut self) -> Result<bool, Error> {
        let held = self
            .tolerate(&ReserveUnit.cdb(), PROBE_TIMEOUT, Refusal::UnknownOpcode)
            .await?;
        if !held {
            debug!("this unit has no RESERVE UNIT");
        }
        Ok(held)
    }

    /// Stop a scan the last program to hold the unit left valid
    ///
    /// While one is, every non-basic command is refused as out of sequence, so
    /// issuing one is how to tell
    async fn stop_stale_scan(&mut self) -> Result<(), Error> {
        match self.windows().await {
            Ok(_) => Ok(()),
            Err(Error::Device(fault))
                if matches!(*fault, Fault::Rejected(Refusal::OutOfSequence, _)) =>
            {
                debug!("a scan was still valid from earlier, stopping it");
                self.abort().await.map(drop)
            }
            Err(e) => Err(e),
        }
    }

    /// Stop any scan in progress, answering whether the unit has the command
    ///
    /// 2-13: the scan block stops where it is, and a scan has to be issued again
    /// to read anything. GOOD comes back even when nothing was running, so this
    /// is also how to get to a known state.
    ///
    /// Safe to issue partway through a readout, at a command boundary. A
    /// capture of NikonScan's own Stop button does exactly that -
    /// last READ's status read, then `C0h`, GOOD 1.6 ms later - so the wait
    /// below is a ceiling rather than something a readout abort spends
    pub async fn abort(&mut self) -> Result<bool, Error> {
        if !self
            .tolerate(&Abort.cdb(), PROBE_TIMEOUT, Refusal::UnknownOpcode)
            .await?
        {
            debug!("this unit has no ABORT");
            return Ok(false);
        }
        // An operation activation command, so it answers before it acts
        self.test_unit_ready(MOVE_TIMEOUT).await?;
        Ok(true)
    }

    /// Stop a scan nothing is going to read
    ///
    /// The caller is already carrying an error, so a failure to stop it is
    /// logged rather than returned
    pub(crate) async fn abandon_scan(&mut self) {
        if let Err(e) = self.abort().await {
            warn!(
                %e,
                "could not stop the scan, so it is left open - the next command \
                 will be refused out of sequence"
            );
        }
    }

    /// Give back whatever is loaded, answering whether the unit did anything
    ///
    /// 2-15-3 `Unload`, which takes no parameter. The captures send an
    /// uninitialized one, so this sends zeros rather than copying that.
    ///
    /// An operation activation command, so the unit answers before the
    /// mechanism has finished and [`execute`](Self::execute) waits it out.
    /// An adapter with nothing to eject, such as a single-slide mount, does
    /// not offer the operation at all: leaving it loaded is not a failure
    pub async fn eject(&mut self) -> Result<bool, Error> {
        if !self.caps.features.execute.supports(Op::Unload) {
            debug!("this unit has no UNLOAD");
            return Ok(false);
        }
        // The next film can be a different film
        self.frames = None;
        match self
            .execute(Op::Unload, Operation::default(), MOVE_TIMEOUT)
            .await
        {
            Ok(()) => Ok(true),
            // `execute` confirms termination with TEST UNIT READY, and once
            // UNLOAD has actually emptied the gate that reports medium not
            // present. That is the operation succeeding, not it failing -
            // the same reasoning `load` already applies to its own empty
            // answer below
            Err(Error::Media(Intervention::NoMedium)) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Take in whatever the adapter has waiting, answering whether anything came
    ///
    /// 2-15-3 `Load`, the mirror of [`eject`](Self::eject) and gated the same
    /// way. A feeder or a cartridge keeps its film behind the gate, so there is
    /// nothing to scan until the unit is told to take some in; an adapter the
    /// operator fills by hand does not offer the operation at all.
    ///
    /// `Ok(false)` covers both nothing to do and nothing left: neither is a
    /// failure, and either way the caller has to ask the operator
    pub async fn load(&mut self) -> Result<bool, Error> {
        if !self.caps.features.execute.supports(Op::Load) {
            debug!("this unit has no LOAD");
            return Ok(false);
        }
        match self
            .execute(Op::Load, Operation::default(), MOVE_TIMEOUT)
            .await
        {
            Ok(_) => Ok(true),
            Err(Error::Media(Intervention::NothingToLoad)) => {
                debug!("the adapter has nothing left to take in");
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Measure the shading correction again, as the Calibrate button of Nikon Scan does
    ///
    /// The correction makes the light and the CCD pixels even. It drifts with the temperature
    /// of the unit, and the drift shows as bands in the scan. Nikon Scan ejects the film first only
    /// for the IA-20 (LS5000.md3 Mac `10100da0`). This refuses loaded film on each adapter, so that
    /// no film is in the light and the caller decides when the film moves
    pub async fn calibrate(&mut self) -> Result<(), Error> {
        if !self.caps.features.execute.supports(Op::SetupShading) {
            return Err(Error::Unsupported {
                op: "calibration",
                reason: "this unit does not offer it".into(),
            });
        }
        if self.media_loaded().await? {
            return Err(Error::Media(Intervention::MediumLoaded));
        }
        match self
            .execute(Op::SetupShading, Operation::default(), CALIBRATION_TIMEOUT)
            .await
        {
            // TEST UNIT READY reports the empty gate when the operation is complete
            Ok(()) | Err(Error::Media(Intervention::NoMedium)) => {}
            Err(e) => return Err(e),
        }
        // Nikon Scan also reads the curves again here
        self.fetch_curves().await;
        Ok(())
    }

    /// Stop an unread pass and release the unit. A browser cannot do this in `Drop`
    pub async fn close(mut self) -> Result<(), Error> {
        if let Err(e) = self.stop_unread().await {
            warn!(%e, "could not stop the scan, so it is left open");
        }
        // Close the transport even if the release fails, so the interface is not left claimed
        let released = if std::mem::take(&mut self.reserved) {
            self.run(&ReleaseUnit.cdb(), Data::None, PROBE_TIMEOUT)
                .await
                .map(drop)
        } else {
            Ok(())
        };
        // Close rather than drop the transport, so a new session can open the unit at once
        let transport = std::mem::replace(&mut self.transport, Box::new(transport::Closed));
        let closed = transport.close().await;
        released?;
        Ok(closed?)
    }

    /// The number of `28h-00h` unit attentions this session received, one for each time a holder or strip went in or out
    ///
    /// The unit reports a change one time, to the next command. Thus a session that opens after a change counts it at open
    pub fn medium_changes(&self) -> u32 {
        self.medium_changes
    }

    /// What the scanner says it can do
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Re-read what the scanner says it can do
    ///
    /// Needed after anything that changes the adapter or holder, since several
    /// fields track those rather than the model.
    ///
    /// The CCD curves are not among them: the page describing them and the rows
    /// they cover are the sensor's, so they outlive an adapter change and are
    /// read once at open rather than again here. Dropping them left every pass
    /// after the first refresh decoding uncorrected
    pub async fn refresh(&mut self) -> Result<(), Error> {
        self.caps = probe::capabilities(self.transport.as_mut()).await?;
        Ok(())
    }

    /// Simple readiness check
    pub async fn test_unit_ready(&mut self, timeout: Duration) -> Result<(), Error> {
        self.run(&TestUnitReady.cdb(), Data::None, timeout).await?;
        Ok(())
    }

    /// One mode page, header and block descriptor included
    pub async fn mode_sense(&mut self, page: u8, control: PageControl) -> Result<Vec<u8>, Error> {
        let cmd = ModeSense::new(page, control);
        let mut buf = vec![0u8; cmd.allocation_length()];
        let completion = self
            .run(&cmd.cdb(), Data::In(&mut buf), PROBE_TIMEOUT)
            .await?;
        buf.truncate(completion.transferred);
        Ok(buf)
    }

    /// Read the divisor back off the unit
    ///
    /// It outlives a session: it holds until the next MODE SELECT, a reset or a
    /// power cycle
    pub async fn units(&mut self) -> Result<u16, Error> {
        let reply = self
            .mode_sense(mode::MEASUREMENT_UNITS, PageControl::Current)
            .await?;
        mode::divisor(&reply)
            .ok_or_else(|| malformed(format!("no measurement units page in {reply:02x?}")))
    }

    /// Count window coordinates in steps of an inch divided by `divisor`
    ///
    /// 2-3-4 note 5 takes only 1200 or the unit's own maximum resolution and
    /// answers anything else with common error 2
    pub async fn set_units(&mut self, divisor: u16) -> Result<(), Error> {
        let max = self.caps.address.x_axis.dpi_range.last;
        if divisor != 1200 && divisor != max {
            return Err(Error::Unsupported {
                op: "measurement units",
                reason: format!("the divisor must be 1200 or {max}, not {divisor}"),
            });
        }

        let list = mode::set_divisor(divisor);
        if enabled!(Level::TRACE) {
            let hex: Vec<String> = list.iter().map(|b| format!("{b:02X}")).collect();
            trace!(divisor, bytes = hex.join(" "), "mode select");
        }
        let cmd = ModeSelect::new(list.len() as u8);
        self.run(&cmd.cdb(), Data::Out(&list), PROBE_TIMEOUT)
            .await?;
        self.divisor = divisor;
        Ok(())
    }

    /// Issue a command, absorbing everything that means "not done yet", and
    /// hand back the completion once it has actually terminated
    ///
    /// A cooperative request is not a blocker: the `DataType::Cooperation`
    /// record is read and the command issued again, so this returns when it
    /// has run. `timeout` budgets the whole command including re-issues, not
    /// one transfer
    pub async fn run(
        &mut self,
        cdb: &[u8],
        data: Data<'_>,
        timeout: Duration,
    ) -> Result<Completion, Error> {
        let (completion, _) = self.run_handshake(cdb, data, timeout).await?;
        Ok(completion)
    }

    /// As [`run`](Self::run), but hands back the cooperation record the unit
    /// asked for
    ///
    /// Only SCAN and READ raise one. 2-7: read the parameter with
    /// `DataType::Cooperation`, do the
    /// work, and issue the command again. SCAN uses this so its caller can
    /// honor whatever the unit asks for once the data is in hand
    pub(crate) async fn run_handshake(
        &mut self,
        cdb: &[u8],
        mut data: Data<'_>,
        timeout: Duration,
    ) -> Result<(Completion, Vec<CooperativeAction>), Error> {
        // The unit refuses most commands while a pass is open, so stop it first. Boxed because stopping sends a command
        if self.unread.is_some() {
            Box::pin(self.stop_unread()).await?;
        }

        // One budget for the command, re-issues included, rather than one each:
        // a fresh timeout per round would let 16 cooperative requests run for 16
        // times what the caller allowed
        let deadline = Instant::now() + timeout;
        let mut cooperations = Vec::new();
        let mut previous: Option<(Coop, CooperativeAction)> = None;
        for _ in 0..=MAX_COOPERATION {
            let payload = data.reborrow();
            let (completion, coop) = self
                .run_cooperative(cdb, payload, deadline, timeout)
                .await?;
            let Some(coop) = coop else {
                return Ok((completion, cooperations));
            };

            // Dispatch on the record rather than the sense: the two specs give
            // the same job different 4th sense bytes.
            //
            // This read carries its own `PROBE_TIMEOUT` rather than the
            // command's deadline: it is a short reply the unit already has in
            // hand, and it is bounded by the cap on the loop
            // Boxed: reading the record is itself a command through `run`
            let record = Box::pin(self.cooperation()).await?;
            debug!(?coop, ?record, "the unit wants something doing");

            // If the unit asks for the same job again at once, the record and
            // the re-issue did not satisfy it. A job can come back after a
            // different job, because one job can clear what another set
            let asked = (coop, record.clone());
            if previous.as_ref() == Some(&asked) {
                return Err(Error::Unsupported {
                    op: "host cooperation",
                    reason: format!("the unit asked for {coop:?} twice over"),
                });
            }
            previous = Some(asked);
            cooperations.push(record);
        }

        Err(Error::Unsupported {
            op: "host cooperation",
            reason: format!(
                "the unit asked for {} jobs and did not start: {cooperations:?}",
                cooperations.len()
            ),
        })
    }

    /// One call at a command, absorbing the polling and state-change retries
    /// that need no host action
    ///
    /// A cooperative request comes back on the `Option` rather than as an
    /// error, for [`run_handshake`](Self::run_handshake) to service
    ///
    /// `deadline` bounds this call and `budget` is only what a timeout reports,
    /// since the deadline is the caller's whole command and the remainder of it
    /// would be a misleading thing to name
    async fn run_cooperative(
        &mut self,
        cdb: &[u8],
        mut data: Data<'_>,
        deadline: Instant,
        budget: Duration,
    ) -> Result<(Completion, Option<Coop>), Error> {
        let mut changes = 0usize;
        // Polling repeats the same outcome, so only log the transitions
        let mut reported: Option<Activity> = None;

        loop {
            let payload = data.reborrow();

            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Transport(transport::Error::Timeout(budget)));
            }

            let completion = self.transport.execute(cdb, payload, left).await?;

            match interpret(&completion) {
                // Done, either quietly or having done something other than what
                // we asked. GET WINDOW is what reports the difference
                Outcome::Complete => return Ok((completion, None)),
                Outcome::CompleteWith(adjustment) => {
                    // The sense-key specific bytes carry a field pointer, which
                    // is the only thing that says what got adjusted
                    info!(
                        ?adjustment,
                        opcode = cdb.first(),
                        sense = ?completion.sense,
                        "the scanner had a note about that"
                    );
                    return Ok((completion, None));
                }

                // The scanner wants post-processing before it will go on
                Outcome::NeedsHost(coop) => return Ok((completion, Some(coop))),

                // Not yet. Polling is re-issuing
                Outcome::Working(activity) => {
                    if reported.replace(activity) != Some(activity) {
                        debug!(?activity, "waiting");
                    }
                    sleep(POLL_INTERVAL).await;
                }

                // Unit attention: the command did not run. Several queue up --
                // ejecting raises an adapter change and a reset. Capabilities
                // track the adapter, so what we cached may now be stale
                Outcome::StateChanged(change) => {
                    debug!(?change, "device state changed under us, re-issuing");
                    // A medium change resets the unit's frame table
                    if change == Change::MediumChanged {
                        self.medium_changes += 1;
                        self.frames = None;
                    }
                    self.refresh().await?;
                    changes += 1;
                    if changes >= MAX_CHANGES {
                        return Err(unsettled(change, changes));
                    }
                }

                terminal => return Err(Error::from_outcome(terminal, &completion)),
            }
        }
    }
}

/// A unit that keeps raising attentions is not faulted, it is unusable
fn unsettled(change: Change, changes: usize) -> Error {
    warn!(
        ?change,
        changes, "giving up on a device that will not settle"
    );
    Error::Unsupported {
        op: "command",
        reason: format!(
            "the unit raised {changes} unit attentions without running it, last {change:?}"
        ),
    }
}

/// A reservation only clears on RELEASE, a reset or a power cycle, so one we
/// drop on the floor locks the unit out of every other program until then
impl Drop for Session {
    fn drop(&mut self) {
        if !self.reserved {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Err(e) = block_on(self.run(&ReleaseUnit.cdb(), Data::None, PROBE_TIMEOUT)) {
            warn!(%e, "could not release the scanner");
        }
        // Only SBP-2 has another initiator to lock out, and a browser has no SBP-2
        #[cfg(target_arch = "wasm32")]
        debug!("the session was dropped without `close`, so the reservation is left");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::caps::other::DataTypes,
        transport::{BoxFuture, Sense, Status},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SCAN: [u8; 6] = [0x1B, 0, 0, 0, 0, 0];

    /// A unit that answers each command through a closure, given the CDB and
    /// the buffer of a data-in phase
    struct Unit<F>(F);

    impl<F: FnMut(&[u8], &mut [u8]) -> Completion + Send> Transport for Unit<F> {
        fn max_transfer(&self) -> usize {
            65536
        }

        fn execute<'a>(
            &'a mut self,
            cdb: &'a [u8],
            data: Data<'a>,
            _: Duration,
        ) -> BoxFuture<'a, Result<Completion, transport::Error>> {
            let completion = match data {
                Data::In(buf) => (self.0)(cdb, buf),
                _ => (self.0)(cdb, &mut []),
            };
            Box::pin(std::future::ready(Ok(completion)))
        }
    }

    /// A unit whose SCAN asks for each job `next` gives, until it gives none,
    /// and whose cooperation record names the job last asked for. The count is
    /// how many SCANs it took
    fn asking(
        mut next: impl FnMut() -> Option<u8> + Send + 'static,
    ) -> (Session, Arc<AtomicUsize>) {
        let scans = Arc::new(AtomicUsize::new(0));
        let counted = scans.clone();
        let mut job = 0;
        let unit = Unit(
            move |cdb: &[u8], buf: &mut [u8]| match (cdb[0], cdb.get(2)) {
                (0x1B, _) => {
                    counted.fetch_add(1, Ordering::Relaxed);
                    match next() {
                        Some(q) => {
                            job = q;
                            Completion {
                                status: Status::CheckCondition,
                                sense: Some(Sense {
                                    key: 0x09,
                                    asc: 0x80,
                                    ascq: q,
                                    tsc: None,
                                    ili: false,
                                    information: None,
                                    raw: Vec::new(),
                                }),
                                transferred: 0,
                            }
                        }
                        None => Completion {
                            status: Status::Good,
                            sense: None,
                            transferred: 0,
                        },
                    }
                }
                // READ of the cooperation record: the 2-11-6 header, then the record
                (0x28, Some(0x87)) => {
                    let mut reply = vec![0x87, 8];
                    reply.extend((CooperativeAction::LENGTH as u32).to_be_bytes());
                    let mut record = [0u8; CooperativeAction::LENGTH];
                    record[0] = job;
                    reply.extend(record);
                    let n = reply.len().min(buf.len());
                    buf[..n].copy_from_slice(&reply[..n]);
                    Completion {
                        status: Status::Good,
                        sense: None,
                        transferred: n,
                    }
                }
                _ => panic!("the unit was not expecting {cdb:02X?}"),
            },
        );

        let mut caps = crate::scan::window::tests::caps();
        caps.features.data_types |= DataTypes::COOP_PARAMS_READ;
        let session = Session {
            divisor: caps.address.x_axis.dpi_range.last,
            caps,
            transport: Box::new(unit),
            frames: None,
            curves: None,
            reserved: false,
            unread: None,
            medium_changes: 0,
        };
        (session, scans)
    }

    fn scan(session: &mut Session) -> Result<(Completion, Vec<CooperativeAction>), Error> {
        block_on(session.run_handshake(&SCAN, Data::None, Duration::from_secs(5)))
    }

    /// Before a multi-reading pass, the LS-50 asks for Averaging, Truncate, then
    /// Averaging again. Its truncation job clears the averaging flag
    #[test]
    fn a_job_can_come_back_after_another() {
        let mut jobs = [0x02, 0x06, 0x02].into_iter();
        let (mut session, scans) = asking(move || jobs.next());
        let (_, cooperations) = scan(&mut session).expect("the scan starts");
        let kinds: Vec<Coop> = cooperations.iter().map(CooperativeAction::kind).collect();
        assert_eq!(kinds, [Coop::Averaging, Coop::Truncate, Coop::Averaging]);
        assert_eq!(scans.load(Ordering::Relaxed), 4);
    }

    /// Reading the record and re-issuing did not satisfy the job, so asking a
    /// third time would get the same answer
    #[test]
    fn the_same_job_straight_back_is_refused() {
        let mut jobs = [0x02, 0x02].into_iter();
        let (mut session, scans) = asking(move || jobs.next());
        assert!(matches!(
            scan(&mut session),
            Err(Error::Unsupported {
                op: "host cooperation",
                ..
            })
        ));
        assert_eq!(scans.load(Ordering::Relaxed), 2);
    }

    /// A session on a unit with or without film, and the operations that it was sent
    fn gate(loaded: bool) -> (Session, Arc<std::sync::Mutex<Vec<u8>>>) {
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = sent.clone();
        let (mut session, _) = asking(|| None);
        session.caps.frames = None;
        session.caps.ccd = None;
        session.caps.features.execute =
            crate::protocol::caps::other::ExecuteOps::of(&[Op::SetupShading]);
        session.transport = Box::new(Unit(move |cdb: &[u8], _: &mut [u8]| {
            let empty = match cdb[0] {
                0x00 => !loaded,
                0xE0 => {
                    log.lock().unwrap().push(cdb[2]);
                    false
                }
                0xC1 => false,
                _ => panic!("the unit was not expecting {cdb:02X?}"),
            };
            Completion {
                status: if empty {
                    Status::CheckCondition
                } else {
                    Status::Good
                },
                sense: empty.then(|| Sense {
                    key: 0x02,
                    asc: 0x3A,
                    ascq: 0x00,
                    tsc: Some(0x01),
                    ili: false,
                    information: None,
                    raw: Vec::new(),
                }),
                transferred: 0,
            }
        }));
        (session, sent)
    }

    /// A unit that fails to start is waited for while it starts again
    #[test]
    fn open_waits_while_a_unit_starts_again() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let (mut session, _) = asking(|| None);
        session.transport = Box::new(Unit(move |cdb: &[u8], _: &mut [u8]| {
            assert_eq!(cdb[0], 0x00, "only TEST UNIT READY is expected");
            let failed = count.fetch_add(1, Ordering::Relaxed) < 2;
            Completion {
                status: if failed {
                    Status::CheckCondition
                } else {
                    Status::Good
                },
                sense: failed.then(|| Sense {
                    key: 0x02,
                    asc: 0x04,
                    ascq: 0x02,
                    tsc: None,
                    ili: false,
                    information: None,
                    raw: Vec::new(),
                }),
                transferred: 0,
            }
        }));
        block_on(session.wait_for_start()).expect("the unit started the second time");
        assert_eq!(asked.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn calibration_refuses_loaded_film_and_sends_nothing() {
        let (mut session, sent) = gate(true);
        assert!(matches!(
            block_on(session.calibrate()),
            Err(Error::Media(Intervention::MediumLoaded))
        ));
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn an_empty_unit_measures_its_shading() {
        let (mut session, sent) = gate(false);
        block_on(session.calibrate()).expect("the gate is empty");
        assert_eq!(*sent.lock().unwrap(), [0xB0]);
    }

    /// Two jobs that alternate with no end stop at the cap
    #[test]
    fn a_cycle_of_jobs_stops_at_the_cap() {
        let mut jobs = [0x02, 0x06].into_iter().cycle();
        let (mut session, scans) = asking(move || jobs.next());
        assert!(matches!(
            scan(&mut session),
            Err(Error::Unsupported {
                op: "host cooperation",
                ..
            })
        ));
        assert_eq!(scans.load(Ordering::Relaxed), MAX_COOPERATION + 1);
    }
}
