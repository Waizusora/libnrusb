//! Contract tests for transactional backend/session state integration.
//!
//! This test-only fake deliberately does not define or stabilize a production
//! backend trait. It verifies the required validate -> native operation ->
//! state commit ordering for the current session state API.

use nrusb_core::{
    parse_configuration_model, ConfigurationModel, ErrorKind, SessionState, UsbError,
};

const CONFIGURATION: [u8; 27] = [
    9, 2, 27, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 0xff, 0, 0, 0, 9, 4, 0, 1, 0, 0xff, 0, 0, 0,
];

fn configuration() -> ConfigurationModel<'static> {
    parse_configuration_model(&CONFIGURATION).expect("valid test configuration")
}

#[derive(Default)]
struct FakeBackend {
    state: SessionState,
    fail_next_native_operation: Option<ErrorKind>,
    native_operations: usize,
}

impl FakeBackend {
    fn native_operation(&mut self) -> Result<(), UsbError> {
        self.native_operations += 1;
        match self.fail_next_native_operation.take() {
            Some(kind) => Err(UsbError::new(kind)),
            None => Ok(()),
        }
    }

    fn set_configuration(&mut self, model: &ConfigurationModel<'_>) -> Result<(), UsbError> {
        let mut candidate = self.state.clone();
        candidate.set_configuration(model)?;
        self.native_operation()?;
        self.state = candidate;
        Ok(())
    }

    fn claim_interface(
        &mut self,
        model: &ConfigurationModel<'_>,
        interface_number: u8,
    ) -> Result<(), UsbError> {
        let mut candidate = self.state.clone();
        candidate.claim_interface(model, interface_number)?;
        self.native_operation()?;
        self.state = candidate;
        Ok(())
    }

    fn set_alternate_setting(
        &mut self,
        model: &ConfigurationModel<'_>,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<(), UsbError> {
        let mut candidate = self.state.clone();
        candidate.set_alternate_setting(model, interface_number, alternate_setting)?;
        self.native_operation()?;
        self.state = candidate;
        Ok(())
    }

    fn release_interface(&mut self, interface_number: u8) -> Result<(), UsbError> {
        let mut candidate = self.state.clone();
        candidate.release_interface(interface_number)?;
        self.native_operation()?;
        self.state = candidate;
        Ok(())
    }
}

#[test]
fn native_configuration_failure_does_not_commit_session_state() {
    let model = configuration();
    let mut backend = FakeBackend {
        fail_next_native_operation: Some(ErrorKind::AccessDenied),
        ..FakeBackend::default()
    };

    let error = backend.set_configuration(&model).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::AccessDenied);
    assert_eq!(backend.state.active_configuration(), None);
    assert_eq!(backend.native_operations, 1);
}

#[test]
fn native_claim_failure_does_not_record_an_interface_claim() {
    let model = configuration();
    let mut state = SessionState::new();
    state.set_configuration(&model).unwrap();
    let mut backend = FakeBackend {
        state,
        fail_next_native_operation: Some(ErrorKind::Busy),
        ..FakeBackend::default()
    };

    let error = backend.claim_interface(&model, 0).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Busy);
    assert_eq!(backend.state.claimed_interface_count(), 0);
}

#[test]
fn native_alternate_setting_failure_preserves_previous_setting() {
    let model = configuration();
    let mut state = SessionState::new();
    state.set_configuration(&model).unwrap();
    state.claim_interface(&model, 0).unwrap();
    let mut backend = FakeBackend {
        state,
        fail_next_native_operation: Some(ErrorKind::Io),
        ..FakeBackend::default()
    };

    let error = backend.set_alternate_setting(&model, 0, 1).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(backend.state.active_alternate_setting(0), Some(0));
}

#[test]
fn native_release_failure_keeps_the_claim_recorded() {
    let model = configuration();
    let mut state = SessionState::new();
    state.set_configuration(&model).unwrap();
    state.claim_interface(&model, 0).unwrap();
    let mut backend = FakeBackend {
        state,
        fail_next_native_operation: Some(ErrorKind::Io),
        ..FakeBackend::default()
    };

    let error = backend.release_interface(0).unwrap_err();

    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(backend.state.claimed_interface_count(), 1);
    assert_eq!(backend.state.active_alternate_setting(0), Some(0));
}

#[test]
fn successful_native_operation_commits_candidate_state() {
    let model = configuration();
    let mut backend = FakeBackend::default();

    backend.set_configuration(&model).unwrap();
    backend.claim_interface(&model, 0).unwrap();
    backend.set_alternate_setting(&model, 0, 1).unwrap();
    backend.release_interface(0).unwrap();

    assert_eq!(backend.state.active_configuration(), Some(1));
    assert_eq!(backend.state.claimed_interface_count(), 0);
    assert_eq!(backend.native_operations, 4);
}
