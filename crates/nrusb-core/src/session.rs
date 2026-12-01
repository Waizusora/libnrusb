//! Backend-independent device-session lifecycle and configuration state.
//!
//! This module validates state transitions only. It does not open OS handles,
//! issue USB requests, claim kernel interfaces, or provide synchronization.
//! A backend must perform the corresponding native operation successfully
//! before committing the matching state transition.

use crate::{ConfigurationModel, ErrorKind, UsbError};

/// Lifecycle phase of an opened device session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SessionPhase {
    /// The session accepts configuration and interface operations.
    Open,
    /// The backend is resolving in-flight work and releasing native resources.
    Closing,
    /// The session was explicitly closed.
    Closed,
    /// The device was disconnected and the session is no longer usable.
    Disconnected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ClaimedInterface {
    number: u8,
    alternate_setting: u8,
}

/// Validates configuration and interface ownership transitions for one session.
///
/// This is a backend-independent state machine, not a native device handle.
/// Methods use exclusive mutable access so a backend can serialize state
/// transitions; a backend that exposes shared or asynchronous access must add
/// its own synchronization and must not commit transitions before native
/// operations succeed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionState {
    phase: SessionPhase,
    active_configuration: Option<u8>,
    claimed_interfaces: Vec<ClaimedInterface>,
}

impl SessionState {
    /// Creates the state for a successfully opened device session.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            phase: SessionPhase::Open,
            active_configuration: None,
            claimed_interfaces: Vec::new(),
        }
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub const fn phase(&self) -> SessionPhase {
        self.phase
    }

    /// Returns the selected configuration value, if configured.
    #[must_use]
    pub const fn active_configuration(&self) -> Option<u8> {
        self.active_configuration
    }

    /// Returns the number of interfaces currently recorded as claimed.
    #[must_use]
    pub fn claimed_interface_count(&self) -> usize {
        self.claimed_interfaces.len()
    }

    /// Returns the selected alternate setting for a claimed interface.
    #[must_use]
    pub fn active_alternate_setting(&self, interface_number: u8) -> Option<u8> {
        self.claimed_interfaces
            .iter()
            .find(|claim| claim.number == interface_number)
            .map(|claim| claim.alternate_setting)
    }

    /// Records a successfully selected configuration.
    ///
    /// The configuration must have a non-zero value and no interfaces may
    /// remain claimed. The backend must issue SET_CONFIGURATION first.
    pub fn set_configuration(&mut self, model: &ConfigurationModel<'_>) -> Result<(), UsbError> {
        self.ensure_open()?;
        if !self.claimed_interfaces.is_empty() {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let value = model.descriptor.configuration_value;
        if value == 0 {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }
        self.active_configuration = Some(value);
        Ok(())
    }

    /// Records successful removal of the active configuration.
    ///
    /// The backend must perform the native unconfiguration operation first.
    pub fn clear_configuration(&mut self) -> Result<(), UsbError> {
        self.ensure_open()?;
        if !self.claimed_interfaces.is_empty() {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        self.active_configuration = None;
        Ok(())
    }

    /// Records a successfully claimed interface, initially at alternate zero.
    ///
    /// The interface must belong to the active configuration. The backend
    /// must successfully acquire the interface before this method is called.
    pub fn claim_interface(
        &mut self,
        model: &ConfigurationModel<'_>,
        interface_number: u8,
    ) -> Result<(), UsbError> {
        self.ensure_open()?;
        self.ensure_matching_configuration(model)?;
        if self
            .claimed_interfaces
            .iter()
            .any(|claim| claim.number == interface_number)
        {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        let has_default = model.alternates.iter().any(|alternate| {
            alternate.interface_number == interface_number && alternate.alternate_setting == 0
        });
        if !has_default {
            return Err(UsbError::new(ErrorKind::NotFound));
        }
        self.claimed_interfaces.push(ClaimedInterface {
            number: interface_number,
            alternate_setting: 0,
        });
        Ok(())
    }

    /// Records a successfully selected alternate setting on a claimed interface.
    ///
    /// The alternate setting must exist in the active configuration. The
    /// backend must successfully issue SET_INTERFACE before this method.
    pub fn set_alternate_setting(
        &mut self,
        model: &ConfigurationModel<'_>,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<(), UsbError> {
        self.ensure_open()?;
        self.ensure_matching_configuration(model)?;
        let Some(claim) = self
            .claimed_interfaces
            .iter_mut()
            .find(|claim| claim.number == interface_number)
        else {
            return Err(UsbError::new(ErrorKind::NotFound));
        };
        let exists = model.alternates.iter().any(|alternate| {
            alternate.interface_number == interface_number
                && alternate.alternate_setting == alternate_setting
        });
        if !exists {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }
        claim.alternate_setting = alternate_setting;
        Ok(())
    }

    /// Records successful release of a claimed interface.
    ///
    /// The backend must complete the native release before this method.
    pub fn release_interface(&mut self, interface_number: u8) -> Result<(), UsbError> {
        self.ensure_open()?;
        let Some(index) = self
            .claimed_interfaces
            .iter()
            .position(|claim| claim.number == interface_number)
        else {
            return Err(UsbError::new(ErrorKind::NotFound));
        };
        self.claimed_interfaces.remove(index);
        Ok(())
    }

    /// Begins orderly shutdown after all claimed interfaces have been released.
    ///
    /// A backend should stop accepting new work and resolve/cancel in-flight
    /// operations before calling finish_close.
    pub fn begin_close(&mut self) -> Result<(), UsbError> {
        self.ensure_open()?;
        if !self.claimed_interfaces.is_empty() {
            return Err(UsbError::new(ErrorKind::Busy));
        }
        self.phase = SessionPhase::Closing;
        Ok(())
    }

    /// Marks a closing session as fully closed after native resources are gone.
    pub fn finish_close(&mut self) -> Result<(), UsbError> {
        if self.phase != SessionPhase::Closing {
            return Err(UsbError::new(ErrorKind::InvalidParameter));
        }
        self.active_configuration = None;
        self.phase = SessionPhase::Closed;
        Ok(())
    }

    /// Invalidates the session after physical or logical device disconnection.
    ///
    /// Disconnect clears all local ownership records. It does not attempt
    /// native release calls because the device is no longer available.
    pub fn disconnect(&mut self) -> Result<(), UsbError> {
        if matches!(
            self.phase,
            SessionPhase::Closed | SessionPhase::Disconnected
        ) {
            return Err(UsbError::new(ErrorKind::NoDevice));
        }
        self.claimed_interfaces.clear();
        self.active_configuration = None;
        self.phase = SessionPhase::Disconnected;
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), UsbError> {
        match self.phase {
            SessionPhase::Open => Ok(()),
            SessionPhase::Disconnected => Err(UsbError::new(ErrorKind::NoDevice)),
            SessionPhase::Closing | SessionPhase::Closed => Err(UsbError::new(ErrorKind::Busy)),
        }
    }

    fn ensure_matching_configuration(
        &self,
        model: &ConfigurationModel<'_>,
    ) -> Result<(), UsbError> {
        if self.active_configuration == Some(model.descriptor.configuration_value) {
            Ok(())
        } else {
            Err(UsbError::new(ErrorKind::InvalidParameter))
        }
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionPhase, SessionState};
    use crate::{parse_configuration_model, ErrorKind};

    const CONFIGURATION: [u8; 27] = [
        9, 2, 27, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 0xff, 0, 0, 0, 9, 4, 0, 1, 0, 0xff, 0, 0, 0,
    ];

    fn model() -> crate::ConfigurationModel<'static> {
        parse_configuration_model(&CONFIGURATION).unwrap()
    }

    #[test]
    fn configuration_claim_alternate_and_release_lifecycle() {
        let model = model();
        let mut state = SessionState::new();
        assert_eq!(state.phase(), SessionPhase::Open);
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        assert_eq!(state.active_alternate_setting(0), Some(0));
        state.set_alternate_setting(&model, 0, 1).unwrap();
        assert_eq!(state.active_alternate_setting(0), Some(1));
        state.release_interface(0).unwrap();
        assert_eq!(state.claimed_interface_count(), 0);
        state.begin_close().unwrap();
        assert_eq!(state.phase(), SessionPhase::Closing);
        state.finish_close().unwrap();
        assert_eq!(state.phase(), SessionPhase::Closed);
        assert_eq!(state.active_configuration(), None);
    }

    #[test]
    fn cannot_claim_before_configuration_is_selected() {
        let model = model();
        let mut state = SessionState::new();
        assert_eq!(
            state.claim_interface(&model, 0).unwrap_err().kind(),
            ErrorKind::InvalidParameter
        );
    }

    #[test]
    fn cannot_change_configuration_while_interface_is_claimed() {
        let model = model();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        assert_eq!(
            state.set_configuration(&model).unwrap_err().kind(),
            ErrorKind::Busy
        );
        assert_eq!(
            state.clear_configuration().unwrap_err().kind(),
            ErrorKind::Busy
        );
    }

    #[test]
    fn cannot_claim_interface_twice() {
        let model = model();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        assert_eq!(
            state.claim_interface(&model, 0).unwrap_err().kind(),
            ErrorKind::Busy
        );
    }

    #[test]
    fn cannot_select_unknown_alternate_setting() {
        let model = model();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        assert_eq!(
            state
                .set_alternate_setting(&model, 0, 7)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidParameter
        );
        assert_eq!(state.active_alternate_setting(0), Some(0));
    }

    #[test]
    fn close_requires_all_interfaces_to_be_released() {
        let model = model();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        assert_eq!(state.begin_close().unwrap_err().kind(), ErrorKind::Busy);
        assert_eq!(state.phase(), SessionPhase::Open);
    }

    #[test]
    fn disconnect_invalidates_configuration_and_claims() {
        let model = model();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.claim_interface(&model, 0).unwrap();
        state.disconnect().unwrap();
        assert_eq!(state.phase(), SessionPhase::Disconnected);
        assert_eq!(state.active_configuration(), None);
        assert_eq!(state.claimed_interface_count(), 0);
        assert_eq!(
            state.claim_interface(&model, 0).unwrap_err().kind(),
            ErrorKind::NoDevice
        );
    }

    #[test]
    fn closed_session_cannot_be_disconnected_or_reused() {
        let model = model();
        let mut state = SessionState::new();
        state.set_configuration(&model).unwrap();
        state.begin_close().unwrap();
        state.finish_close().unwrap();
        assert_eq!(state.disconnect().unwrap_err().kind(), ErrorKind::NoDevice);
        assert_eq!(
            state.set_configuration(&model).unwrap_err().kind(),
            ErrorKind::Busy
        );
    }
}
