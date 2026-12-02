use async_trait::async_trait;
use crate::uar::runtime::tool_admission::HostDispatch;
use std::sync::{Arc, Mutex};

use super::runner::*;
use super::types::*;

#[derive(Debug)]
pub struct RemoteRunner {
    client: reqwest::Client,
    base_url: String,
    auth_token: Option<String>,
}

/// An early HTTP response or a dropped request must also close a body
/// that the connection driver may still be polling on another task.
#[derive(Default)]
struct CommandBody {
    closed: Arc<Mutex<bool>>,
}

impl Drop for CommandBody {
    fn drop(&mut self) {
        *self.closed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    }
}

impl RemoteRunner {
    #[must_use]
    pub fn new(base_url: String, auth_token: Option<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url,
            auth_token,
        }
    }

    pub(crate) fn guards_command_body(runner: &(dyn SandboxRunner + 'static)) -> bool {
        HostDispatch::active() && runner.implementation_type() == std::any::TypeId::of::<Self>()
    }

    pub(crate) async fn record_command_failure(read_only: bool) {
        let recorded = if !HostDispatch::payload_submitted() {
            HostDispatch::record_unsubmitted().await
        } else if !read_only {
            HostDispatch::record_unknown().await
        } else {
            Ok(())
        };
        if let Err(error) = recorded {
            tracing::warn!(%error, "Remote sandbox dispatch disposition could not be recorded");
        }
    }

    async fn send_command(
        &self, method: &str, payload: &impl serde::Serialize,
        failed: impl FnOnce(reqwest::Error) -> SandboxError,
    ) -> Result<reqwest::Response, SandboxError> {
        let request = self.build_request(method);
        if !HostDispatch::active() {
            return request.json(payload).send().await.map_err(failed);
        }
        let bytes = serde_json::to_vec(payload)
            .map_err(|_| SandboxError::ExecutionFailed("remote command serialization failed".into()))?;
        let length = bytes.len();
        let body = CommandBody::default();
        let closed = Arc::clone(&body.closed);
        let frame = HostDispatch::inherit(async move {
            let mut leases = HostDispatch::leases().await.map_err(std::io::Error::other)?;
            let closed = closed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if *closed { return Err(std::io::Error::other("remote command body is closed")); }
            for lease in &mut leases { lease.commit(); }
            HostDispatch::mark_payload_submitted();
            Ok(bytes)
        });
        // Headers can be transmitted before the transport requests a body.
        // Only this single data frame carries the command, handle or content.
        let response = request.header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONTENT_LENGTH, length.to_string())
            .body(reqwest::Body::wrap_stream(futures::stream::once(frame))).send().await;
        drop(body);
        if !HostDispatch::payload_submitted() {
            return Err(SandboxError::ExecutionFailed("remote command body was not submitted".into()));
        }
        response.map_err(failed)
    }

    fn build_request(&self, method: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/{method}", self.base_url);
        let mut req = self.client.post(&url);
        if let Some(ref token) = self.auth_token {
            req = req.bearer_auth(token);
        }
        req
    }
}

#[async_trait]
impl SandboxRunner for RemoteRunner {
    fn enforces_isolation(&self) -> bool {
        // The configured remote sandbox service is the trusted enforcement
        // boundary. This client submits SandboxConfig to it and never executes
        // a command locally; this declaration is not remote attestation.
        true
    }

    async fn create(&self, config: SandboxConfig) -> Result<SandboxHandle, SandboxError> {
        let resp = self
            .build_request("create")
            .json(&config)
            .send()
            .await
            .map_err(|_| SandboxError::OutcomeUnknown("remote create acknowledgment unavailable".into()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            // This protocol has no negative acknowledgment proving rollback.
            // A received HTTP failure is distinct from a missing response, but
            // neither establishes whether the remote effect was committed.
            return Err(SandboxError::OutcomeUnknown(format!(
                "remote create returned HTTP {status} without an effect acknowledgment"
            )));
        }

        #[derive(serde::Deserialize)]
        struct CreateResponse {
            id: String,
        }

        let cr: CreateResponse = resp
            .json()
            .await
            .map_err(|_| SandboxError::OutcomeUnknown("remote create response has no valid resource binding".into()))?;

        if cr.id.is_empty() {
            return Err(SandboxError::OutcomeUnknown("remote create returned an empty resource binding".into()));
        }

        Ok(SandboxHandle {
            id: cr.id,
            session_id: None,
        })
    }

    async fn execute(
        &self,
        handle: &SandboxHandle,
        request: ExecutionRequest,
    ) -> Result<ExecutionResult, SandboxError> {
        #[derive(serde::Serialize)]
        struct ExecPayload {
            sandbox_id: String,
            #[serde(flatten)]
            request: ExecutionRequest,
        }

        let resp = self.send_command("execute", &ExecPayload {
            sandbox_id: handle.id.clone(), request,
        }, |_| SandboxError::OutcomeUnknown("remote execute acknowledgment unavailable".into())).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(SandboxError::OutcomeUnknown(format!(
                "remote execute returned HTTP {status} without an effect acknowledgment"
            )));
        }

        resp.json()
            .await
            .map_err(|_| SandboxError::OutcomeUnknown("remote execute response has no valid effect acknowledgment".into()))
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        content: &[u8],
    ) -> Result<(), SandboxError> {
        #[derive(serde::Serialize)]
        struct WritePayload {
            sandbox_id: String,
            path: String,
            content_base64: String,
        }

        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(content);

        let resp = self.send_command("write_file", &WritePayload {
            sandbox_id: handle.id.clone(), path: path.to_string(), content_base64: encoded,
        }, |_| SandboxError::OutcomeUnknown("remote write acknowledgment unavailable".into())).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(SandboxError::OutcomeUnknown(format!(
                "remote write returned HTTP {status} without an effect acknowledgment"
            )));
        }

        Ok(())
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, SandboxError> {
        #[derive(serde::Serialize)]
        struct ReadPayload {
            sandbox_id: String,
            path: String,
        }

        #[derive(serde::Deserialize)]
        struct ReadResponse {
            content_base64: String,
        }

        let resp = self.send_command("read_file", &ReadPayload {
            sandbox_id: handle.id.clone(), path: path.to_string(),
        }, |error| SandboxError::FileError(error.to_string())).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(SandboxError::FileError(format!("HTTP {status}: {body}")));
        }

        let rr: ReadResponse = resp
            .json()
            .await
            .map_err(|e| SandboxError::FileError(e.to_string()))?;

        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(&rr.content_base64)
            .map_err(|e| SandboxError::FileError(format!("base64 decode error: {e}")))
    }

    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        #[derive(serde::Serialize)]
        struct DestroyPayload {
            sandbox_id: String,
        }

        let resp = self
            .build_request("destroy")
            .json(&DestroyPayload {
                sandbox_id: handle.id,
            })
            .send()
            .await
            .map_err(|_| SandboxError::OutcomeUnknown("remote destroy acknowledgment unavailable".into()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(SandboxError::OutcomeUnknown(format!(
                "remote destroy returned HTTP {status} without an effect acknowledgment"
            )));
        }

        Ok(())
    }

    fn capabilities(&self) -> RunnerCapabilities {
        RunnerCapabilities {
            supports_long_running: true,
            supports_networking: true,
            max_execution_seconds: None,
            runner_type: RunnerType::Remote,
        }
    }
}
