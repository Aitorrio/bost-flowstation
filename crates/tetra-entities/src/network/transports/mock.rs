//! Mock transport for testing. Records sent payloads and stubs all receives.

use std::collections::VecDeque;
use std::time::Instant;

use super::{NetworkAddress, NetworkError, NetworkMessage, NetworkTransport};

pub struct MockTransport {
    connected: bool,
    sent: Vec<Vec<u8>>,
    inbound: VecDeque<Vec<u8>>,
    brew_extensions: Vec<String>,
    brew_links: (Option<String>, Option<String>),
    /// What the next `connect()` calls answer, first to last; `Ok` when the list is empty.
    connect_results: VecDeque<Result<(), NetworkError>>,
    connects: usize,
}

impl MockTransport {
    pub fn new() -> Self {
        Self {
            connected: false,
            sent: Vec::new(),
            inbound: VecDeque::new(),
            brew_extensions: Vec::new(),
            brew_links: (None, None),
            connect_results: VecDeque::new(),
            connects: 0,
        }
    }

    /// Brew extensions the mock server offers on connect (see `server_brew_extensions`).
    pub fn with_brew_extensions(mut self, extensions: &[&str]) -> Self {
        self.brew_extensions = extensions.iter().map(|e| e.to_string()).collect();
        self
    }

    /// The telemetry and control address the mock server gives on connect (see
    /// `server_brew_links`).
    pub fn with_brew_links(mut self, telemetry: Option<&str>, control: Option<&str>) -> Self {
        self.brew_links = (telemetry.map(str::to_string), control.map(str::to_string));
        self
    }

    /// Make the next `connect()` fail with `error` (queued; later calls succeed again).
    pub fn fail_next_connect(&mut self, error: NetworkError) {
        self.connect_results.push_back(Err(error));
    }

    /// How often `connect()` was called.
    pub fn connects(&self) -> usize {
        self.connects
    }

    pub fn sent_payloads(&self) -> &[Vec<u8>] {
        &self.sent
    }

    /// Queue a raw payload that will be returned by the next `receive_reliable()` call.
    pub fn push_inbound(&mut self, payload: Vec<u8>) {
        self.inbound.push_back(payload);
    }
}

impl NetworkTransport for MockTransport {
    fn connect(&mut self) -> Result<(), NetworkError> {
        self.connects += 1;
        if let Some(Err(e)) = self.connect_results.pop_front() {
            self.connected = false;
            return Err(e);
        }
        self.connected = true;
        Ok(())
    }

    fn send_reliable(&mut self, payload: &[u8]) -> Result<(), NetworkError> {
        if !self.connected {
            return Err(NetworkError::SendFailed("not connected".into()));
        }
        self.sent.push(payload.to_vec());
        Ok(())
    }

    fn send_unreliable(&mut self, payload: &[u8]) -> Result<(), NetworkError> {
        self.send_reliable(payload)
    }

    fn receive_reliable(&mut self) -> Vec<NetworkMessage> {
        self.inbound
            .drain(..)
            .map(|payload| NetworkMessage {
                source: NetworkAddress::Custom {
                    scheme: "mock".into(),
                    address: "test".into(),
                },
                payload,
                timestamp: Instant::now(),
            })
            .collect()
    }

    fn receive_unreliable(&mut self) -> Vec<NetworkMessage> {
        vec![]
    }

    fn wait_for_response_reliable(&mut self) -> Result<NetworkMessage, NetworkError> {
        Err(NetworkError::Timeout)
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn disconnect(&mut self) {
        self.connected = false;
    }

    fn server_brew_extensions(&self) -> &[String] {
        &self.brew_extensions
    }

    fn server_brew_links(&self) -> (Option<&str>, Option<&str>) {
        (self.brew_links.0.as_deref(), self.brew_links.1.as_deref())
    }
}
