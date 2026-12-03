//! Combine a native request’s borrowed stop and progress controls.
use how_far::{
    Child, Execution, PhaseSpec, PlanError, Pulse, Report, SharedPulse, Stop, StopReason, Total,
    WithStop,
};

pub(crate) enum Observation<'a> {
    Pulse(&'a dyn Pulse),
    Combined(WithStop<'a>),
}
impl Observation<'_> {
    fn inner(&self) -> &dyn Pulse {
        match self {
            Self::Pulse(pulse) => *pulse,
            Self::Combined(pulse) => pulse,
        }
    }
}
impl Stop for Observation<'_> {
    #[track_caller]
    fn check(&self) -> Result<(), StopReason> {
        self.inner().check()
    }
    fn may_stop(&self) -> bool {
        self.inner().may_stop()
    }
}
impl Report for Observation<'_> {
    #[track_caller]
    fn advance(&self, n: u64) {
        self.inner().advance(n)
    }
    fn may_report(&self) -> bool {
        self.inner().may_report()
    }
}
impl Pulse for Observation<'_> {
    #[track_caller]
    fn record_issue(&self, error: PlanError) {
        self.inner().record_issue(error)
    }
    fn split(
        &self,
        execution: Execution,
        parts: &[PhaseSpec<'_>],
    ) -> Result<alloc::vec::Vec<Child<'_>>, PlanError> {
        self.inner().split(execution, parts)
    }
    fn start(&self) -> Result<(), PlanError> {
        self.inner().start()
    }
    fn set_total(&self, total: Total) -> Result<(), PlanError> {
        self.inner().set_total(total)
    }
    fn share(&self) -> Result<SharedPulse, PlanError> {
        self.inner().share()
    }
}

pub(crate) fn borrowed<'a>(
    pulse: Option<&'a dyn Pulse>,
    stop: Option<&'a dyn Stop>,
) -> Observation<'a> {
    let pulse = pulse.unwrap_or(&how_far::NoPulse);
    match stop {
        Some(stop) => Observation::Combined(WithStop::borrowed(pulse, stop)),
        None => Observation::Pulse(pulse),
    }
}
