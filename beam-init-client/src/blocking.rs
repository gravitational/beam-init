use std::collections::BTreeMap;
use std::ffi::c_int;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use beam_init_api::{CreateService, Service, ServiceStatus, ServiceStatusKind, VersionResponse};
use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::Error;

/// A blocking client for the beam-init API.
///
/// # Examples
///
/// ```no_run
/// use std::collections::BTreeMap;
/// use beam_init_api::{CreateService, RestartPolicy};
/// use beam_init_client::blocking::Client;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let client = Client::new()?;
/// client.create_service(
///     "example",
///     CreateService {
///         cmd: "/usr/bin/sleep".to_owned(),
///         args: vec!["infinity".to_owned()],
///         env: BTreeMap::default(),
///         labels: [("field".to_string(), "value".to_string())].into(),
///         restart_policy: RestartPolicy::default(),
///         liveness: None,
///         pty: false,
///         graceful_termination_period: 0,
///     },
/// )?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Client {
    client: reqwest::blocking::Client,
}

const THIRTY_SECONDS: Duration = Duration::from_secs(30);

/// This macro builds a path to a service combined with an action. The service name is validated at runtime, but the action is
/// always  under our full control. This macro enforces that at compile-time by demanding that it be a literal.
macro_rules! service_action_path {
    ($name: expr, $action: literal) => {
        service_path($name).map(|service| format!("{service}/{}", $action))
    };
}

impl Client {
    /// Creates a client connected to the default beam-init API socket.
    pub fn new() -> Result<Self, Error> {
        Client::with_socket(beam_init_api::API_SOCKET_PATH)
    }

    /// Creates a client connected to the beam-init API at `path`.
    pub fn with_socket(path: impl AsRef<Path>) -> Result<Self, Error> {
        if !std::fs::exists(&path).map_err(Error::Io)? {
            return Err(Error::SocketNotFound);
        }
        let client = reqwest::blocking::ClientBuilder::new()
            .unix_socket(path.as_ref())
            .timeout(None)
            .build()
            .map_err(|e| Error::Creation(e.to_string()))?;

        Ok(Self { client })
    }

    /// Creates and starts a service with the provided configuration.
    ///
    /// Returns the configuration accepted by beam-init.
    pub fn create_service(
        &self,
        name: &str,
        service: CreateService,
    ) -> Result<CreateService, Error> {
        self.post(&service_path(name)?, service)
    }

    /// Returns the current status of every registered service, keyed by name.
    pub fn list_services(&self) -> Result<BTreeMap<String, ServiceStatus>, Error> {
        self.get("/services")
    }

    /// Stops the service. When `prune` is `true`, the service is removed after it stops.
    pub fn stop_service(&self, name: &str, prune: bool) -> Result<(), Error> {
        if prune {
            self.delete(&service_path(name)?)
        } else {
            self.post(&service_action_path!(name, "stop")?, ())
        }
    }

    /// Stops and starts the service.
    pub fn restart_service(&self, name: &str) -> Result<(), Error> {
        self.post(&service_action_path!(name, "restart")?, ())
    }

    /// Returns the configuration and current state of the service.
    pub fn show_service(&self, name: &str) -> Result<Service, Error> {
        self.post(&service_action_path!(name, "show")?, ())
    }

    /// Pauses the process for the service.
    pub fn freeze_service(&self, name: &str) -> Result<(), Error> {
        self.post(&service_action_path!(name, "freeze")?, ())
    }

    /// Resumes the paused process for the service.
    pub fn thaw_service(&self, name: &str) -> Result<(), Error> {
        self.post(&service_action_path!(name, "thaw")?, ())
    }

    /// Returns the buffered logs for the service.
    pub fn logs(&self, name: &str) -> Result<String, Error> {
        let path = format!("{}?follow=false", service_action_path!(name, "logs")?);
        let resp: reqwest::blocking::Response = self.get_raw(&path)?;
        resp.text().map_err(|e| Error::Decode(e.to_string()))
    }

    /// Opens a stream of logs for the service.
    ///
    /// The returned reader yields buffered log lines first, then waits for new
    /// output from the service.
    pub fn follow_logs(&self, name: &str) -> Result<impl Read, Error> {
        // Other requests have a timeout of 30s, but this request should not time out.
        let timeout = None;
        let path = format!("{}?follow=true", service_action_path!(name, "logs")?);
        self.get_raw_with_timeout(&path, timeout)
    }

    /// Used to notify beam-init that this client has attached to the pty of a service.
    ///
    /// This will instruct beam-init to send the service process group to the
    /// foreground.
    pub fn notify_pty_attached(&self, name: &str) -> Result<(), Error> {
        self.post(&service_action_path!(name, "notify_pty_attached")?, ())
    }

    /// Used to notify beam-init that this client has detached from the pty of a service.
    ///
    /// This will instruct beam-init to send the service process group to the
    /// background.
    pub fn notify_pty_detached(&self, name: &str) -> Result<(), Error> {
        self.post(&service_action_path!(name, "notify_pty_detached")?, ())
    }

    pub fn send_signal(&self, name: &str, sig: c_int) -> Result<(), Error> {
        self.post(&service_action_path!(name, "send_signal")?, sig)
    }

    pub fn wait_service_state(
        &self,
        name: &str,
        state_kind: ServiceStatusKind,
        timeout: Option<Duration>,
    ) -> Result<ServiceStatus, Error> {
        self.get_raw_with_timeout(
            &format!(
                "{}?state={}",
                service_action_path!(name, "wait")?,
                state_kind
            ),
            timeout,
        )?
        .json()
        .map_err(|e| Error::Decode(e.to_string()))
    }

    pub fn version(&self) -> Result<VersionResponse, Error> {
        self.get("/version")
    }

    fn request(&self, method: Method, path: &str) -> reqwest::blocking::RequestBuilder {
        debug_assert!(path.starts_with('/'));
        self.client
            .request(method, format!("http://beam-init{path}"))
    }

    fn send(req: reqwest::blocking::RequestBuilder) -> Result<reqwest::blocking::Response, Error> {
        let resp = req
            .send()
            .map_err(|error| Error::Transport(error.to_string()))?;

        if let Err(e) = resp.error_for_status_ref() {
            let body = resp.text().unwrap_or_else(|e| e.to_string());

            let status = e.status().unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

            return Err(Error::Response { status, body });
        }

        Ok(resp)
    }

    fn get_raw(&self, path: &str) -> Result<reqwest::blocking::Response, Error> {
        self.get_raw_with_timeout(path, Some(THIRTY_SECONDS))
    }

    fn get_raw_with_timeout(
        &self,
        path: &str,
        timeout: Option<Duration>,
    ) -> Result<reqwest::blocking::Response, Error> {
        match timeout {
            Some(timeout) => Self::send(self.request(Method::GET, path).timeout(timeout)),
            None => Self::send(self.request(Method::GET, path)),
        }
    }

    fn get<U: DeserializeOwned>(&self, path: &str) -> Result<U, Error> {
        self.get_raw(path)?
            .json()
            .map_err(|e| Error::Decode(e.to_string()))
    }

    fn post<T: Serialize, U: DeserializeOwned>(&self, path: &str, body: T) -> Result<U, Error> {
        Self::send(
            self.request(Method::POST, path)
                .json(&body)
                .timeout(THIRTY_SECONDS),
        )?
        .json()
        .map_err(|e| Error::Decode(e.to_string()))
    }

    fn delete<U: DeserializeOwned>(&self, path: &str) -> Result<U, Error> {
        Self::send(self.request(Method::DELETE, path).timeout(THIRTY_SECONDS))?
            .json()
            .map_err(|e| Error::Decode(e.to_string()))
    }
}

fn service_path(name: &str) -> Result<String, Error> {
    let is_clean = |ch: char| ch.is_ascii_alphanumeric() || "._-".contains(ch);
    if name.chars().all(is_clean) {
        Ok(format!("/service/{name}"))
    } else {
        Err(Error::Transport("Invalid service name".to_string()))
    }
}
