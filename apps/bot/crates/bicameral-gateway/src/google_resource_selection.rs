//! Daemon-owned Google Drive ledger-folder setup and validation (#1085,
//! ARCH-0007 Decision 2).
//!
//! Implements the provider-owned resource-selection seam required before
//! canonical `product.create` with a Google descriptor. On an explicit
//! owner action the daemon provisions the folder itself with its stored
//! `drive` credential (see [`crate::google_drive_provisioning`]): it finds
//! or creates the Bicameral Shared Drive, creates one ledger folder, shares
//! that folder with the owner's Workspace domain, and validates it with a
//! fail-closed Drive `files.get`. There is no Picker and no browser-supplied
//! folder id: Google's native Picker only supports `drive.file`, which
//! cannot serve cross-operator Join.
//!
//! Both routes require a valid hosted-bridge session, because start changes
//! the owner's Drive. Start answers at once with a `Pending` session and
//! provisioning runs in a background task, serialized per daemon; the SPA
//! polls the status route for the terminal projection.
//!
//! Authority boundary: folder validation grants resource readiness only.
//! It does not create a Product, append an event, create SourceBinding,
//! approve ingestion, grant membership, or publish Cloud state. The
//! hosted SPA never receives Google access/refresh tokens; it sees only
//! the redacted [`ResourceSelectionProjection`].

use bicameral_api::provider_resource::{
    ProviderResourceDescriptor, ProviderResourceState, ResourceSelectionProjection,
};
use chrono::{DateTime, Utc};
use std::future::Future;
use std::pin::Pin;

/// Drive folder MIME type required for readiness.
pub const DRIVE_FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";

/// Lifetime of a selection session before it expires.
///
/// Bounds how long a daemon-validated folder may be carried into
/// `product.create` (#1264). Thirty minutes covers a real operator setting
/// up storage and then returning to the create dialog; a real run at ten
/// minutes expired twice before Create.
pub const SELECTION_SESSION_TTL_SECONDS: i64 = 1_800;

// ── Drive metadata probe ──────────────────────────────────────────

/// Safe subset of Drive `files.get` metadata used for validation.
///
/// Contains no secret material and no file content. `Debug` is derived
/// deliberately: every field is already a safe provider fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveFileMetadata {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub trashed: bool,
    /// Present when the file lives in a shared drive.
    pub drive_id: Option<String>,
    pub can_add_children: bool,
    pub can_list_children: Option<bool>,
}

/// Typed failures from the Drive metadata probe. Never carries token
/// material; provider detail is reduced to a safe operator message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveProbeError {
    /// Credential rejected by the provider (401/403 auth class).
    CredentialRejected,
    /// Resource does not exist or is not accessible to the connected
    /// Google account under the granted `drive` scope.
    NotAccessible,
    /// Provider returned an error outside the auth/not-found classes.
    Provider { safe_message: String },
    /// Transport-level failure reaching the provider.
    Network { safe_message: String },
}

pub type DriveProbeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DriveFileMetadata, DriveProbeError>> + Send + 'a>>;

/// Injected Drive `files.get` transport.
///
/// The live implementation calls the Drive REST API with
/// `supportsAllDrives=true` and a narrow `fields` projection; tests
/// inject deterministic doubles. The access token flows through this
/// boundary transiently and must never be logged or stored by
/// implementations.
pub trait DriveResourceProbe: Send + Sync {
    fn get_file_metadata<'a>(
        &'a self,
        access_token: &'a str,
        file_id: &'a str,
    ) -> DriveProbeFuture<'a>;
}

/// Live Drive REST probe.
pub struct HttpDriveResourceProbe {
    client: reqwest::Client,
}

impl HttpDriveResourceProbe {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl DriveResourceProbe for HttpDriveResourceProbe {
    fn get_file_metadata<'a>(
        &'a self,
        access_token: &'a str,
        file_id: &'a str,
    ) -> DriveProbeFuture<'a> {
        Box::pin(async move {
            let url = format!(
                "https://www.googleapis.com/drive/v3/files/{}?supportsAllDrives=true&fields=id,name,mimeType,trashed,driveId,capabilities/canAddChildren,capabilities/canListChildren",
                file_id
            );
            let response = self
                .client
                .get(&url)
                .bearer_auth(access_token)
                .send()
                .await
                .map_err(|_| DriveProbeError::Network {
                    safe_message: "Could not reach Google Drive.".into(),
                })?;

            match response.status().as_u16() {
                200 => {}
                401 | 403 => return Err(DriveProbeError::CredentialRejected),
                404 => return Err(DriveProbeError::NotAccessible),
                status => {
                    return Err(DriveProbeError::Provider {
                        safe_message: format!("Google Drive returned status {status}."),
                    })
                }
            }

            let json: serde_json::Value =
                response
                    .json()
                    .await
                    .map_err(|_| DriveProbeError::Provider {
                        safe_message: "Google Drive returned an unreadable response.".into(),
                    })?;

            Ok(DriveFileMetadata {
                id: json["id"].as_str().unwrap_or_default().to_string(),
                name: json["name"].as_str().unwrap_or_default().to_string(),
                mime_type: json["mimeType"].as_str().unwrap_or_default().to_string(),
                trashed: json["trashed"].as_bool().unwrap_or(false),
                drive_id: json["driveId"].as_str().map(String::from),
                can_add_children: json["capabilities"]["canAddChildren"]
                    .as_bool()
                    .unwrap_or(false),
                can_list_children: json["capabilities"]["canListChildren"].as_bool(),
            })
        })
    }
}

// ── Selection session state ───────────────────────────────────────

/// Terminal or pending outcome of one setup attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOutcome {
    /// Provisioning is in flight in a background task. If the daemon exits
    /// mid-run the session is gone with it; while it is here it can never
    /// validate a create.
    Pending,
    Ready(ProviderResourceDescriptor),
    Failed {
        state: ProviderResourceState,
        message: String,
    },
}

/// A daemon-memory resource-selection session.
///
/// Creation-attempt context only: never persisted, never registry state,
/// and never exposed beyond the redacted projection. It holds no
/// credential, authorization code, or OAuth state.
///
/// A session is bound to the hosted-bridge pairing that started it and,
/// once Ready, to the Google identity whose credential provisioned the
/// folder. Neither binding is authorization to write: a create re-checks
/// both and revalidates the folder with the provider first.
#[derive(Debug, Clone)]
pub struct ResourceSelectionSession {
    pub session_id: String,
    pub created_at: DateTime<Utc>,
    pub outcome: SelectionOutcome,
    /// Hosted-bridge session token of the paired caller that started setup.
    pub bridge_session_token: String,
    /// Cloud account bound to that pairing.
    pub cloud_account_id: String,
    /// Normalized Google account that owns the provisioned storage; set
    /// only together with a `Ready` outcome.
    pub owner_google_account: Option<String>,
    /// Idempotency key of the `product.create` this `Ready` selection was
    /// first validated for. A selection authorizes one Product: retries of
    /// that same create may reuse it, a different create may not.
    pub claimed_by_create: Option<String>,
}

impl ResourceSelectionSession {
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        now >= self.created_at + chrono::Duration::seconds(SELECTION_SESSION_TTL_SECONDS)
    }

    /// Whether this session belongs to exactly the given paired caller.
    pub fn is_bound_to(&self, bridge: &crate::state::HostedBridgePairingSession) -> bool {
        !self.bridge_session_token.is_empty()
            && self.bridge_session_token == bridge.session_token
            && self.cloud_account_id == bridge.cloud_account_id
    }
}

/// Project a session into the safe wire shape.
pub fn selection_projection(outcome: &SelectionOutcome) -> ResourceSelectionProjection {
    match outcome {
        SelectionOutcome::Pending => ResourceSelectionProjection {
            provider: "google".into(),
            state: ProviderResourceState::PendingSelection,
            message: "Setting up Google Drive storage.".into(),
            resource: None,
        },
        SelectionOutcome::Ready(descriptor) => ResourceSelectionProjection {
            provider: "google".into(),
            state: ProviderResourceState::Ready,
            message: "Folder validated for Bicameral event storage.".into(),
            resource: Some(descriptor.clone()),
        },
        SelectionOutcome::Failed { state, message } => ResourceSelectionProjection {
            provider: "google".into(),
            state: *state,
            message: message.clone(),
            resource: None,
        },
    }
}

// ── Fail-closed validation ────────────────────────────────────────

/// Validate probed folder metadata against the readiness contract.
///
/// Fail-closed: readiness requires an accessible, non-trashed folder the
/// current credential can add children to. Everything else maps to a
/// typed non-ready state with a safe message.
pub fn validate_folder_metadata(
    selected_id: &str,
    metadata: &DriveFileMetadata,
) -> Result<ProviderResourceDescriptor, (ProviderResourceState, String)> {
    if metadata.id != selected_id {
        return Err((
            ProviderResourceState::NotReady,
            "Google Drive returned metadata for a different resource.".into(),
        ));
    }
    if metadata.mime_type != DRIVE_FOLDER_MIME_TYPE {
        return Err((
            ProviderResourceState::NotReady,
            "The ledger item is not a folder.".into(),
        ));
    }
    if metadata.trashed {
        return Err((
            ProviderResourceState::NotReady,
            "The ledger folder is in the trash.".into(),
        ));
    }
    if !metadata.can_add_children {
        return Err((
            ProviderResourceState::ActionNeeded,
            "Bicameral cannot create files in the ledger folder.".into(),
        ));
    }
    Ok(ProviderResourceDescriptor {
        provider: "google".into(),
        resource_kind: "drive_folder".into(),
        folder_id: metadata.id.clone(),
        folder_display_name: metadata.name.clone(),
        drive_id: metadata.drive_id.clone(),
        mime_type: metadata.mime_type.clone(),
        can_add_children: metadata.can_add_children,
        can_list_children: metadata.can_list_children,
    })
}

/// Map a probe error to a typed non-ready selection state.
pub fn probe_error_state(error: &DriveProbeError) -> (ProviderResourceState, String) {
    match error {
        DriveProbeError::CredentialRejected => (
            ProviderResourceState::ActionNeeded,
            "Google rejected the connection credential. Reconnect Google and retry.".into(),
        ),
        DriveProbeError::NotAccessible => (
            ProviderResourceState::NotReady,
            "The ledger folder does not exist or is not accessible.".into(),
        ),
        DriveProbeError::Provider { safe_message } | DriveProbeError::Network { safe_message } => {
            (ProviderResourceState::NotReady, safe_message.clone())
        }
    }
}

// ── Desktop credential binding for Google token refresh (#1264) ────

/// Read the Desktop client credential envelope that a successful Connect
/// persisted in the OS keyring, and return its secret only when the envelope
/// is bound to exactly this `client_id` and `config_version`.
///
/// Never logs or returns the secret elsewhere; a missing, unparsable, or
/// rotated envelope yields `None` so the caller fails closed instead of
/// attempting a code exchange Google would reject.
pub(crate) fn stored_desktop_credential(
    secrets: &dyn bicameral_config::SecretsStore,
    client_id: &str,
    config_version: Option<&str>,
) -> Option<String> {
    let raw = secrets.read_secret(
        bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
        bicameral_config::GOOGLE_CLIENT_CREDENTIAL_KEY,
    )?;
    let envelope =
        bicameral_config::GoogleClientCredentialEnvelopeV1::from_secret_string(&raw).ok()?;
    let config_version = config_version.unwrap_or_default();
    if !envelope.matches_binding(client_id, config_version)
        || envelope.client_secret.trim().is_empty()
    {
        return None;
    }
    Some(envelope.client_secret)
}

// ── Descriptor validation for operator-scoped create (#1264) ──────

/// Outcome of checking a hosted `product.create` Google descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventStoreFolderValidation {
    /// The command carries no Google folder descriptor; nothing to stamp.
    NotRequested,
    /// No live `Ready` selection for this folder belongs to this paired
    /// caller. Nothing is stamped and the runtime fails closed.
    NoMatchingSelection,
    /// The selection was found and the folder revalidated with the provider
    /// for the same Google identity, just now, and the selection is claimed
    /// by this create. The runtime binds its provider writes to these facts.
    Validated(ValidatedEventStoreFolder),
    /// The selection was found but revalidation failed. The create must be
    /// refused with this typed state and safe message.
    Refused {
        state: ProviderResourceState,
        message: String,
    },
}

/// Facts the daemon revalidated for a hosted `product.create`, stamped into
/// daemon-derived authority so the runtime can bind the actual provider
/// writes to them (see `bicameral_runtime::drive_api_transport`'s
/// write-bound token provider).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedEventStoreFolder {
    pub folder_id: String,
    pub drive_id: String,
    pub owner_google_account: String,
}

/// The live `Ready` selection for `folder_id` that belongs to `bridge`,
/// with the Google identity it was provisioned for. Pure session lookup:
/// performs no provider call and is not, by itself, authorization.
pub async fn ready_selection_for(
    state: &AppState,
    bridge: &crate::state::HostedBridgePairingSession,
    folder_id: &str,
) -> Option<(ProviderResourceDescriptor, String)> {
    ready_selection_session_for(state, bridge, folder_id)
        .await
        .map(|(_, descriptor, owner, _)| (descriptor, owner))
}

/// Decide whether a hosted `product.create` may carry its Google Drive
/// folder descriptor into the runtime.
///
/// This is the only way a hosted `product.create` descriptor becomes
/// daemon-validated: the browser can transport the descriptor it read from
/// the redacted projection, but a folder the daemon never validated, a
/// selection that expired or failed, a selection started by another paired
/// caller, or a different folder all yield no stamp and the runtime fails
/// closed. A matching cached `Ready` selection is not continuing
/// authorization: the folder is revalidated with the provider, against the
/// Google identity that provisioned it, before the first canonical write.
pub async fn validated_event_store_folder(
    state: &AppState,
    bridge: &crate::state::HostedBridgePairingSession,
    command: &bicameral_api::tool_request::ToolCommand,
) -> EventStoreFolderValidation {
    use bicameral_api::product_creation::ProductEventStoreDescriptor;
    use bicameral_api::tool_request::ToolCommand;

    let ToolCommand::ProductCreate(params) = command else {
        return EventStoreFolderValidation::NotRequested;
    };
    let Some(ProductEventStoreDescriptor::Google { folder_id }) = &params.event_store_descriptor
    else {
        return EventStoreFolderValidation::NotRequested;
    };
    let Some((session_id, descriptor, owner, claimed_by)) =
        ready_selection_session_for(state, bridge, folder_id).await
    else {
        return EventStoreFolderValidation::NoMatchingSelection;
    };
    let refused = |(state, message): (ProviderResourceState, String)| {
        EventStoreFolderValidation::Refused { state, message }
    };
    let create_key = params.idempotency_key.as_str();
    if claimed_by.as_deref().is_some_and(|key| key != create_key) {
        return refused(selection_already_used());
    }
    let access_token = match crate::routes::google_drive_access_token(state).await {
        Ok(token) => token,
        Err(_) => {
            return refused((
                ProviderResourceState::ActionNeeded,
                "Bicameral could not use the Google connection to re-check Drive storage. \
                 Reconnect Google and set up storage again."
                    .into(),
            ))
        }
    };
    let Some(drive_id) = descriptor.drive_id.clone().filter(|id| !id.is_empty()) else {
        return refused((
            ProviderResourceState::NotReady,
            "The ledger folder is not in the Bicameral shared drive.".into(),
        ));
    };
    // Serialize with provisioning and other Drive ACL work on this daemon.
    let _single_flight = state.drive_provisioning_lock.lock().await;
    match crate::google_drive_provisioning::revalidate_ledger_folder(
        state.drive_storage_provisioner.as_ref(),
        state.drive_resource_probe.as_ref(),
        &access_token,
        &owner,
        &descriptor,
    )
    .await
    {
        Ok(()) => {}
        Err(refusal) => return refused(refusal),
    }
    // Claim the selection for this create while still holding the Drive
    // lock, so two different creates cannot both be authorized by it. The
    // session is re-read: it must still be the same live, bound selection.
    let now = Utc::now();
    let mut sessions = state.resource_selection_sessions.write().await;
    let Some(session) = sessions.get_mut(&session_id).filter(|session| {
        !session.is_expired(now)
            && session.is_bound_to(bridge)
            && session.owner_google_account.as_deref() == Some(owner.as_str())
            && matches!(&session.outcome, SelectionOutcome::Ready(d) if *d == descriptor)
    }) else {
        return EventStoreFolderValidation::NoMatchingSelection;
    };
    match &session.claimed_by_create {
        Some(key) if key != create_key => return refused(selection_already_used()),
        _ => session.claimed_by_create = Some(create_key.to_string()),
    }
    EventStoreFolderValidation::Validated(ValidatedEventStoreFolder {
        folder_id: folder_id.clone(),
        drive_id,
        owner_google_account: owner,
    })
}

fn selection_already_used() -> (ProviderResourceState, String) {
    (
        ProviderResourceState::ActionNeeded,
        "This Drive storage setup was already used to create another Product. Set up storage \
         again for a new Product."
            .into(),
    )
}

/// [`ready_selection_for`], also returning the session id and its claim.
async fn ready_selection_session_for(
    state: &AppState,
    bridge: &crate::state::HostedBridgePairingSession,
    folder_id: &str,
) -> Option<(String, ProviderResourceDescriptor, String, Option<String>)> {
    let now = Utc::now();
    let sessions = state.resource_selection_sessions.read().await;
    sessions.values().find_map(
        |session| match (&session.outcome, &session.owner_google_account) {
            (SelectionOutcome::Ready(descriptor), Some(owner))
                if !session.is_expired(now)
                    && session.is_bound_to(bridge)
                    && descriptor.provider == "google"
                    && descriptor.folder_id == folder_id =>
            {
                Some((
                    session.session_id.clone(),
                    descriptor.clone(),
                    owner.clone(),
                    session.claimed_by_create.clone(),
                ))
            }
            _ => None,
        },
    )
}

// ── HTTP surface ──────────────────────────────────────────────────

use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bicameral_api::provider_resource::ResourceSelectionStartOutcome;

/// Routes for daemon-owned Google ledger-folder setup.
///
/// Mounted under the existing `/api/v1/setup/` browser-data-plane prefix;
/// the hosted SPA drives them but never receives token material.
pub fn resource_selection_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/setup/google/resource-selection/start",
            post(resource_selection_start),
        )
        .route(
            "/api/v1/setup/google/resource-selection/select-drive",
            post(resource_selection_select_drive),
        )
        .route(
            "/api/v1/setup/google/resource-selection/:session_id",
            get(resource_selection_status),
        )
}

fn start_action_needed(message: &str) -> Response {
    (
        StatusCode::OK,
        Json(ResourceSelectionStartOutcome::ActionNeeded {
            provider: "google".into(),
            message: message.into(),
        }),
    )
        .into_response()
}

/// Upper bound for one whole provisioning run. Each Drive call has its own
/// request timeout; this bounds the sequence, including time spent waiting
/// for another run to release the provisioning lock.
pub const PROVISIONING_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

const PROVISIONING_TIMED_OUT_MESSAGE: &str =
    "Google Drive storage setup took too long and was stopped. Try again.";

const PROVISIONING_STOPPED_MESSAGE: &str =
    "Google Drive storage setup stopped unexpectedly. Try again.";

/// Record the terminal outcome of a run. Only a session that is still
/// `Pending` is advanced, so a recorded outcome is never overwritten.
async fn record_outcome(
    state: &AppState,
    session_id: &str,
    outcome: SelectionOutcome,
    owner_google_account: Option<String>,
) {
    let mut sessions = state.resource_selection_sessions.write().await;
    if let Some(entry) = sessions.get_mut(session_id) {
        if matches!(entry.outcome, SelectionOutcome::Pending) {
            // The identity is recorded only alongside a Ready outcome.
            entry.owner_google_account = match &outcome {
                SelectionOutcome::Ready(_) => owner_google_account,
                _ => None,
            };
            entry.outcome = outcome;
        }
    }
}

/// Run provisioning for one session and always record a terminal outcome.
///
/// Runs detached from the HTTP request, so the request timeout can never
/// drop it halfway. The inner task holds the daemon's provisioning lock for
/// the whole run; a timeout or a panic in it is recorded as a typed failure.
/// If the daemon exits mid-run the session is gone with it, and a session
/// that is still `Pending` never validates a create.
async fn run_provisioning(state: AppState, session_id: String, access_token: String) {
    let run_state = state.clone();
    let run = tokio::spawn(async move {
        let provision = async {
            let _single_flight = run_state.drive_provisioning_lock.lock().await;
            crate::google_drive_provisioning::provision_ledger_storage(
                run_state.drive_storage_provisioner.as_ref(),
                run_state.drive_resource_probe.as_ref(),
                run_state.secrets_store.as_ref(),
                &access_token,
                Utc::now(),
            )
            .await
        };
        match tokio::time::timeout(PROVISIONING_RUN_TIMEOUT, provision).await {
            Ok(Ok(provisioned)) => (
                SelectionOutcome::Ready(provisioned.descriptor),
                Some(provisioned.owner_google_account),
            ),
            Ok(Err((state, message))) => (SelectionOutcome::Failed { state, message }, None),
            Err(_) => (
                SelectionOutcome::Failed {
                    state: ProviderResourceState::NotReady,
                    message: PROVISIONING_TIMED_OUT_MESSAGE.into(),
                },
                None,
            ),
        }
    });
    let (outcome, owner) = run.await.unwrap_or_else(|_| {
        (
            SelectionOutcome::Failed {
                state: ProviderResourceState::NotReady,
                message: PROVISIONING_STOPPED_MESSAGE.into(),
            },
            None,
        )
    });
    record_outcome(&state, &session_id, outcome, owner).await;
}

/// `POST /setup/google/resource-selection/start`: begin provisioning the
/// Product ledger folder.
///
/// Requires a valid hosted-bridge session: this call changes the owner's
/// Drive (Shared Drive, folder, domain share), so an unpaired caller is
/// rejected before any credential read, provider call, or session insert.
/// It also requires the stored Google connection credential to record the
/// `drive` grant; without it the call returns `action_needed` and reaches
/// no provider.
///
/// Provisioning runs in a background task so the request timeout cannot
/// drop it halfway. The response carries the session id of a `Pending`
/// session; the SPA polls the status route for the terminal projection.
/// Each call creates a new ledger folder (see the limitation noted in
/// [`crate::google_drive_provisioning`]).
async fn resource_selection_start(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    use crate::routes::GoogleDriveAccessTokenError;

    let bridge = match crate::routes::validate_bridge_session(&state, &headers).await {
        Ok(bridge) => bridge,
        Err(rejection) => return rejection,
    };

    let access_token = match crate::routes::google_drive_access_token(&state).await {
        Ok(token) => token,
        Err(GoogleDriveAccessTokenError::NotConnected) => {
            return start_action_needed("Connect Google before setting up Drive storage.");
        }
        Err(GoogleDriveAccessTokenError::MissingDriveGrant) => {
            return start_action_needed(crate::routes::GOOGLE_DRIVE_SCOPE_NOT_GRANTED_MESSAGE);
        }
        Err(GoogleDriveAccessTokenError::Rejected) => {
            return start_action_needed(
                "Google rejected the connection credential. Reconnect Google and retry.",
            );
        }
        Err(GoogleDriveAccessTokenError::Unavailable) => {
            return start_action_needed(
                "Bicameral could not refresh the Google credential. Check the connection and \
                 retry.",
            );
        }
    };

    let session_id = format!("rsel-{}", uuid::Uuid::new_v4());
    let now = Utc::now();
    {
        let mut sessions = state.resource_selection_sessions.write().await;
        // Expired sessions are dropped opportunistically so abandoned
        // attempts cannot accumulate.
        sessions.retain(|_, session| !session.is_expired(now));
        sessions.insert(
            session_id.clone(),
            ResourceSelectionSession {
                session_id: session_id.clone(),
                created_at: now,
                outcome: SelectionOutcome::Pending,
                bridge_session_token: bridge.session_token.clone(),
                cloud_account_id: bridge.cloud_account_id.clone(),
                owner_google_account: None,
                claimed_by_create: None,
            },
        );
    }

    tokio::spawn(run_provisioning(
        state.clone(),
        session_id.clone(),
        access_token,
    ));

    (
        StatusCode::OK,
        Json(ResourceSelectionStartOutcome::Started {
            provider: "google".into(),
            selection_session_id: session_id,
        }),
    )
        .into_response()
}

/// `GET /setup/google/resource-selection/:session_id`: safe projection.
///
/// Requires a valid hosted-bridge session: a `Ready` projection carries the
/// folder descriptor, which an unpaired caller must not read. A session
/// started by a different pairing is reported as not found.
async fn resource_selection_status(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    let bridge = match crate::routes::validate_bridge_session(&state, &headers).await {
        Ok(bridge) => bridge,
        Err(rejection) => return rejection,
    };
    let session = {
        let sessions = state.resource_selection_sessions.read().await;
        sessions.get(&session_id).cloned()
    };
    match session {
        Some(session) if !session.is_expired(Utc::now()) && session.is_bound_to(&bridge) => {
            (StatusCode::OK, Json(selection_projection(&session.outcome))).into_response()
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(ResourceSelectionProjection {
                provider: "google".into(),
                state: ProviderResourceState::NotReady,
                message: "Selection session not found or expired.".into(),
                resource: None,
            }),
        )
            .into_response(),
    }
}

/// Body of the owner's explicit Shared Drive selection.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectDriveRequest {
    shared_drive_id: String,
    /// The owner acknowledges choosing the drive themselves: the daemon
    /// cannot prove which drive a lost `drives.create` produced.
    owner_confirms_selection: bool,
}

/// `POST /setup/google/resource-selection/select-drive`: after a
/// `drives.create` whose response was lost, the owner explicitly chooses
/// the Shared Drive to use, so setup can continue without creating a second
/// drive.
///
/// This is an owner selection contract, not automatic recovery: the daemon
/// does not infer that the drive is the one its request created. It requires
/// a valid hosted-bridge session, the stored Google `drive` credential and
/// `owner_confirms_selection: true`; the drive id is supplied by the owner and
/// is never found by name.
/// [`crate::google_drive_provisioning::bind_owner_selected_shared_drive`]
/// performs every check (including refusing when more than one drive could
/// be the one) and changes nothing unless all of them pass. No folder, grant
/// or Product is created here.
async fn resource_selection_select_drive(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    request: Result<Json<SelectDriveRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    use crate::routes::GoogleDriveAccessTokenError;

    // The session check runs before the body is looked at, so an unpaired
    // caller always gets 401, whatever it sends.
    if let Err(rejection) = crate::routes::validate_bridge_session(&state, &headers).await {
        return rejection;
    }
    let Ok(Json(request)) = request else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ResourceSelectionProjection {
                provider: "google".into(),
                state: ProviderResourceState::NotReady,
                message: "Supply the shared drive ID and confirm that you are choosing it.".into(),
                resource: None,
            }),
        )
            .into_response();
    };
    let access_token = match crate::routes::google_drive_access_token(&state).await {
        Ok(token) => token,
        Err(GoogleDriveAccessTokenError::MissingDriveGrant) => {
            return start_action_needed(crate::routes::GOOGLE_DRIVE_SCOPE_NOT_GRANTED_MESSAGE);
        }
        Err(_) => {
            return start_action_needed(
                "Bicameral could not use the Google connection. Reconnect Google and retry.",
            );
        }
    };
    let _single_flight = state.drive_provisioning_lock.lock().await;
    let outcome = crate::google_drive_provisioning::bind_owner_selected_shared_drive(
        state.drive_storage_provisioner.as_ref(),
        state.secrets_store.as_ref(),
        &access_token,
        crate::google_drive_provisioning::OwnerDriveSelection {
            shared_drive_id: &request.shared_drive_id,
            owner_confirmed: request.owner_confirms_selection,
        },
        Utc::now(),
    )
    .await;
    let (status, state, message) = match outcome {
        Ok(_) => (
            StatusCode::OK,
            ProviderResourceState::PendingSelection,
            "Shared drive selected. Set up storage again to create the ledger folder.".to_string(),
        ),
        Err((state, message)) => (StatusCode::CONFLICT, state, message),
    };
    (
        status,
        Json(ResourceSelectionProjection {
            provider: "google".into(),
            state,
            message,
            resource: None,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_metadata() -> DriveFileMetadata {
        DriveFileMetadata {
            id: "folder-123".into(),
            name: "Bicameral Events".into(),
            mime_type: DRIVE_FOLDER_MIME_TYPE.into(),
            trashed: false,
            drive_id: None,
            can_add_children: true,
            can_list_children: Some(true),
        }
    }

    #[test]
    fn valid_folder_produces_redacted_descriptor() {
        let descriptor = validate_folder_metadata("folder-123", &folder_metadata()).unwrap();
        assert_eq!(descriptor.provider, "google");
        assert_eq!(descriptor.resource_kind, "drive_folder");
        assert_eq!(descriptor.folder_id, "folder-123");
        assert_eq!(descriptor.mime_type, DRIVE_FOLDER_MIME_TYPE);
        assert!(descriptor.can_add_children);
    }

    #[test]
    fn shared_drive_folder_retains_drive_id_as_safe_metadata() {
        let mut metadata = folder_metadata();
        metadata.drive_id = Some("shared-drive-9".into());
        let descriptor = validate_folder_metadata("folder-123", &metadata).unwrap();
        assert_eq!(descriptor.drive_id.as_deref(), Some("shared-drive-9"));
    }

    #[test]
    fn non_folder_fails_closed() {
        let mut metadata = folder_metadata();
        metadata.mime_type = "application/pdf".into();
        let (state, _) = validate_folder_metadata("folder-123", &metadata).unwrap_err();
        assert_eq!(state, ProviderResourceState::NotReady);
    }

    #[test]
    fn trashed_folder_fails_closed() {
        let mut metadata = folder_metadata();
        metadata.trashed = true;
        let (state, _) = validate_folder_metadata("folder-123", &metadata).unwrap_err();
        assert_eq!(state, ProviderResourceState::NotReady);
    }

    #[test]
    fn cannot_add_children_fails_closed_as_action_needed() {
        let mut metadata = folder_metadata();
        metadata.can_add_children = false;
        let (state, _) = validate_folder_metadata("folder-123", &metadata).unwrap_err();
        assert_eq!(state, ProviderResourceState::ActionNeeded);
    }

    #[test]
    fn mismatched_resource_identity_fails_closed() {
        let (state, _) = validate_folder_metadata("folder-OTHER", &folder_metadata()).unwrap_err();
        assert_eq!(state, ProviderResourceState::NotReady);
    }

    const SESSION_BRIDGE_TOKEN: &str = "bridge-token-a";
    const SESSION_ACCOUNT: &str = "acct-a";

    fn test_session(now: DateTime<Utc>) -> ResourceSelectionSession {
        ResourceSelectionSession {
            session_id: "rsel-1".into(),
            created_at: now,
            outcome: SelectionOutcome::Pending,
            bridge_session_token: SESSION_BRIDGE_TOKEN.into(),
            cloud_account_id: SESSION_ACCOUNT.into(),
            owner_google_account: None,
            claimed_by_create: None,
        }
    }

    fn ready_session(now: DateTime<Utc>, folder_id: &str) -> ResourceSelectionSession {
        let mut session = test_session(now);
        session.outcome = SelectionOutcome::Ready(ready_descriptor(folder_id));
        session.owner_google_account = Some("owner@example.com".into());
        session
    }

    fn bridge(token: &str, account: &str) -> crate::state::HostedBridgePairingSession {
        let now = Utc::now();
        crate::state::HostedBridgePairingSession {
            session_token: token.into(),
            pairing_id: None,
            origin: "https://app.bicameral-ai.com".into(),
            cloud_account_id: account.into(),
            paired_at: now,
            expires_at: now + chrono::Duration::hours(1),
            revoked: false,
        }
    }

    fn ready_descriptor(folder_id: &str) -> ProviderResourceDescriptor {
        ProviderResourceDescriptor {
            provider: "google".into(),
            resource_kind: "drive_folder".into(),
            folder_id: folder_id.into(),
            folder_display_name: "Bicameral Events".into(),
            drive_id: None,
            mime_type: DRIVE_FOLDER_MIME_TYPE.into(),
            can_add_children: true,
            can_list_children: Some(true),
        }
    }

    fn create_command(folder_id: Option<&str>) -> bicameral_api::tool_request::ToolCommand {
        create_command_with_key(folder_id, "k")
    }

    fn create_command_with_key(
        folder_id: Option<&str>,
        idempotency_key: &str,
    ) -> bicameral_api::tool_request::ToolCommand {
        bicameral_api::tool_request::ToolCommand::ProductCreate(
            bicameral_api::product_creation::ProductCreateParams {
                idempotency_key: idempotency_key.into(),
                product_display_name: "P".into(),
                event_store_descriptor: folder_id.map(|id| {
                    bicameral_api::product_creation::ProductEventStoreDescriptor::Google {
                        folder_id: id.into(),
                    }
                }),
                asserted_cloud_account_id: Some("acct".into()),
                team_display_name: None,
                verified_domain: None,
                event_store_hint: None,
                required_connection: None,
            },
        )
    }

    #[track_caller]
    fn assert_validated(outcome: EventStoreFolderValidation, folder_id: &str) {
        match outcome {
            EventStoreFolderValidation::Validated(validated) => {
                assert_eq!(validated.folder_id, folder_id);
                assert!(!validated.drive_id.is_empty());
                assert_eq!(validated.owner_google_account, "owner@example.com");
            }
            other => panic!("expected Validated({folder_id}), got {other:?}"),
        }
    }

    async fn state_with_session(session: ResourceSelectionSession) -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let audit = bicameral_audit::store::AuditStore::open(dir.path()).unwrap();
        let state = AppState::new(audit);
        state
            .resource_selection_sessions
            .write()
            .await
            .insert(session.session_id.clone(), session);
        // Keep the tempdir alive for the test body by leaking it; audit
        // stores in these unit tests are never read back.
        std::mem::forget(dir);
        state
    }

    #[tokio::test]
    async fn ready_selection_requires_the_exact_folder_and_the_same_pairing() {
        let state = state_with_session(ready_session(Utc::now(), "folder-abc")).await;
        let owner = bridge(SESSION_BRIDGE_TOKEN, SESSION_ACCOUNT);
        let (descriptor, google) = ready_selection_for(&state, &owner, "folder-abc")
            .await
            .expect("owning pairing sees its selection");
        assert_eq!(descriptor.folder_id, "folder-abc");
        assert_eq!(google, "owner@example.com");
        // A different folder the daemon never validated is not matched.
        assert!(ready_selection_for(&state, &owner, "folder-other")
            .await
            .is_none());
        // Another pairing, or the same token re-bound to another account,
        // cannot use the selection.
        for other in [
            bridge("bridge-token-b", SESSION_ACCOUNT),
            bridge(SESSION_BRIDGE_TOKEN, "acct-b"),
        ] {
            assert!(ready_selection_for(&state, &other, "folder-abc")
                .await
                .is_none());
            assert_eq!(
                validated_event_store_folder(&state, &other, &create_command(Some("folder-abc")))
                    .await,
                EventStoreFolderValidation::NoMatchingSelection
            );
        }
        // No descriptor at all is never stamped.
        assert_eq!(
            validated_event_store_folder(&state, &owner, &create_command(None)).await,
            EventStoreFolderValidation::NotRequested
        );
    }

    #[tokio::test]
    async fn ready_selection_without_a_bound_google_identity_is_not_matched() {
        let mut session = ready_session(Utc::now(), "folder-abc");
        session.owner_google_account = None;
        let state = state_with_session(session).await;
        let owner = bridge(SESSION_BRIDGE_TOKEN, SESSION_ACCOUNT);
        assert!(ready_selection_for(&state, &owner, "folder-abc")
            .await
            .is_none());
    }

    #[tokio::test]
    async fn validated_folder_ignores_pending_failed_and_expired_sessions() {
        let now = Utc::now();
        let owner = bridge(SESSION_BRIDGE_TOKEN, SESSION_ACCOUNT);
        let pending = test_session(now);
        let state = state_with_session(pending).await;
        assert_eq!(
            validated_event_store_folder(&state, &owner, &create_command(Some("folder-abc"))).await,
            EventStoreFolderValidation::NoMatchingSelection
        );

        let mut failed = test_session(now);
        failed.session_id = "rsel-failed".into();
        failed.outcome = SelectionOutcome::Failed {
            state: ProviderResourceState::NotReady,
            message: "The ledger folder is in the trash.".into(),
        };
        let state = state_with_session(failed).await;
        assert_eq!(
            validated_event_store_folder(&state, &owner, &create_command(Some("folder-abc"))).await,
            EventStoreFolderValidation::NoMatchingSelection
        );

        let mut expired = ready_session(
            now - chrono::Duration::seconds(SELECTION_SESSION_TTL_SECONDS + 1),
            "folder-abc",
        );
        expired.session_id = "rsel-expired".into();
        let state = state_with_session(expired).await;
        assert_eq!(
            validated_event_store_folder(&state, &owner, &create_command(Some("folder-abc"))).await,
            EventStoreFolderValidation::NoMatchingSelection,
            "a stale selection must not validate a create"
        );
    }

    #[tokio::test]
    async fn matching_selection_without_a_usable_credential_is_refused() {
        // The default in-memory store holds no Google credential, so the
        // folder cannot be revalidated: the create is refused, not stamped.
        let state = state_with_session(ready_session(Utc::now(), "folder-abc")).await;
        let owner = bridge(SESSION_BRIDGE_TOKEN, SESSION_ACCOUNT);
        assert!(matches!(
            validated_event_store_folder(&state, &owner, &create_command(Some("folder-abc"))).await,
            EventStoreFolderValidation::Refused {
                state: ProviderResourceState::ActionNeeded,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn non_create_commands_are_never_stamped() {
        let state = state_with_session(ready_session(Utc::now(), "folder-abc")).await;
        let owner = bridge(SESSION_BRIDGE_TOKEN, SESSION_ACCOUNT);
        let publish = bicameral_api::tool_request::ToolCommand::ProductPublish(
            bicameral_api::product_creation::ProductPublishParams {
                product_id: "prd_x".into(),
                idempotency_key: "k".into(),
            },
        );
        assert_eq!(
            validated_event_store_folder(&state, &owner, &publish).await,
            EventStoreFolderValidation::NotRequested
        );
    }

    #[test]
    fn stored_desktop_credential_requires_a_binding_matched_envelope() {
        use bicameral_config::SecretsStore;
        let store = bicameral_config::InMemorySecretsStore::new();
        // Absent envelope: fail closed.
        assert_eq!(
            stored_desktop_credential(&store, "client-a", Some("1")),
            None
        );

        let envelope = bicameral_config::GoogleClientCredentialEnvelopeV1::new(
            "desktop-secret",
            "client-a",
            "1",
            Utc::now(),
        )
        .unwrap();
        store
            .write_secret(
                bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
                bicameral_config::GOOGLE_CLIENT_CREDENTIAL_KEY,
                &envelope.to_secret_string().unwrap(),
            )
            .unwrap();

        assert_eq!(
            stored_desktop_credential(&store, "client-a", Some("1")).as_deref(),
            Some("desktop-secret")
        );
        // Rotated client id or config version: fail closed.
        assert_eq!(
            stored_desktop_credential(&store, "client-b", Some("1")),
            None
        );
        assert_eq!(
            stored_desktop_credential(&store, "client-a", Some("2")),
            None
        );
    }

    #[test]
    fn session_expiry_is_bounded() {
        let now = Utc::now();
        let session = test_session(now);
        assert!(!session.is_expired(now));
        assert!(
            session.is_expired(now + chrono::Duration::seconds(SELECTION_SESSION_TTL_SECONDS + 1))
        );
    }

    #[test]
    fn probe_error_states_are_typed_and_safe() {
        let (state, message) = probe_error_state(&DriveProbeError::CredentialRejected);
        assert_eq!(state, ProviderResourceState::ActionNeeded);
        assert!(!message.contains("token"));
        let (state, _) = probe_error_state(&DriveProbeError::NotAccessible);
        assert_eq!(state, ProviderResourceState::NotReady);
    }
    // ── Endpoint tests ────────────────────────────────────────────

    use crate::google_drive_provisioning::test_support::{Call, ScriptedProvisioner};
    use crate::google_drive_provisioning::DriveAccount;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tower::ServiceExt;

    const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";

    /// Probe double that reports every folder inside `drive_id` and counts
    /// calls.
    struct CountingProbe {
        drive_id: String,
        calls: AtomicUsize,
    }

    impl CountingProbe {
        fn in_drive(drive_id: &str) -> Arc<Self> {
            Arc::new(Self {
                drive_id: drive_id.into(),
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl DriveResourceProbe for CountingProbe {
        fn get_file_metadata<'a>(
            &'a self,
            _access_token: &'a str,
            file_id: &'a str,
        ) -> DriveProbeFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut metadata = folder_metadata();
            metadata.id = file_id.into();
            metadata.drive_id = Some(self.drive_id.clone());
            Box::pin(async move { Ok(metadata) })
        }
    }

    fn store_google_credential(
        state: &AppState,
        scope: Option<&str>,
        expires_in_seconds: Option<u64>,
        obtained_at: DateTime<Utc>,
    ) {
        let envelope = bicameral_config::OAuthTokenEnvelopeV1::from_token_exchange(
            "stored-access-token".into(),
            Some("stored-refresh-token".into()),
            expires_in_seconds,
            Some("Bearer".into()),
            scope.map(String::from),
            obtained_at,
        );
        state
            .secrets_store
            .write_secret(
                bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
                bicameral_config::connections::connection_keys::OAUTH_TOKEN_KEY,
                &envelope.to_secret_string().unwrap(),
            )
            .unwrap();
    }

    fn setup_app(
        provisioner: Arc<ScriptedProvisioner>,
        probe: Arc<CountingProbe>,
    ) -> (Router, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let audit = bicameral_audit::store::AuditStore::open(dir.path()).unwrap();
        std::mem::forget(dir);
        let state = AppState::new(audit)
            .with_drive_resource_probe(probe)
            .with_drive_storage_provisioner(provisioner);
        pair(&state, BRIDGE_TOKEN, chrono::Duration::hours(1));
        let app = Router::new()
            .merge(resource_selection_routes())
            .with_state(state.clone());
        (app, state)
    }

    const BRIDGE_TOKEN: &str = "bridge-session-token-for-tests";

    async fn paired_bridge(state: &AppState) -> crate::state::HostedBridgePairingSession {
        state
            .hosted_bridge_sessions
            .read()
            .await
            .get(BRIDGE_TOKEN)
            .cloned()
            .expect("test pairing")
    }

    /// Register a hosted-bridge session, as an approved pairing would.
    fn pair(state: &AppState, token: &str, lifetime: chrono::Duration) {
        let now = Utc::now();
        state.hosted_bridge_sessions.try_write().unwrap().insert(
            token.to_string(),
            crate::state::HostedBridgePairingSession {
                session_token: token.to_string(),
                pairing_id: None,
                origin: "https://app.bicameral-ai.com".to_string(),
                cloud_account_id: "acct-test-123".to_string(),
                paired_at: now,
                expires_at: now + lifetime,
                revoked: false,
            },
        );
    }

    async fn request_json(
        app: &Router,
        method: &str,
        uri: &str,
    ) -> (StatusCode, serde_json::Value) {
        request_json_as(app, method, uri, Some(BRIDGE_TOKEN)).await
    }

    async fn request_json_as(
        app: &Router,
        method: &str,
        uri: &str,
        bridge_token: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = bridge_token {
            builder = builder.header("x-bridge-session-token", token);
        }
        let req = builder.body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 16384).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    const START_URI: &str = "/api/v1/setup/google/resource-selection/start";

    /// Start setup and wait for the background run to record its outcome,
    /// so a test can assert on provider calls and the terminal projection.
    async fn start(app: &Router) -> serde_json::Value {
        let json = start_without_waiting(app).await;
        if let Some(session_id) = json["selection_session_id"].as_str() {
            settle(app, session_id).await;
        }
        json
    }

    async fn start_without_waiting(app: &Router) -> serde_json::Value {
        let (status, json) = request_json(app, "POST", START_URI).await;
        assert_eq!(status, StatusCode::OK);
        json
    }

    /// Poll the status route until the session leaves `pending_selection`.
    async fn settle(app: &Router, session_id: &str) -> serde_json::Value {
        for _ in 0..400 {
            let (_, projection) = status_of(app, session_id).await;
            if projection["state"] != "pending_selection" {
                return projection;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("provisioning did not reach a terminal outcome");
    }

    async fn status_of(app: &Router, session_id: &str) -> (StatusCode, serde_json::Value) {
        request_json(
            app,
            "GET",
            &format!("/api/v1/setup/google/resource-selection/{session_id}"),
        )
        .await
    }

    #[tokio::test]
    async fn start_provisions_limits_validates_and_projects_ready() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner.clone(), probe.clone());
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());

        let started = start(&app).await;
        assert_eq!(started["outcome"], "started");
        assert!(
            started.get("url").is_none(),
            "no browser URL: nothing to pick"
        );
        let session_id = started["selection_session_id"].as_str().unwrap();

        let (status, projection) = status_of(&app, session_id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(projection["state"], "ready");
        assert_eq!(projection["resource"]["folder_id"], "ledger-folder-1");
        assert_eq!(projection["resource"]["drive_id"], "created-drive-1");
        let wire = projection.to_string();
        assert!(!wire.contains("stored-access-token"));
        assert!(!wire.contains("stored-refresh-token"));

        // Provisioning restricts folder inheritance and verifies the effective
        // ACL. It must never issue a domain or user writer grant at setup.
        let permission_calls: Vec<Call> = provisioner
            .calls()
            .into_iter()
            .filter(|call| {
                matches!(
                    call,
                    Call::LimitFolder(_)
                        | Call::VerifyFolder { .. }
                        | Call::GrantUser { .. }
                        | Call::RevokeUser { .. }
                )
            })
            .collect();
        assert_eq!(
            permission_calls,
            vec![
                Call::LimitFolder("ledger-folder-1".into()),
                Call::VerifyFolder {
                    folder_id: "ledger-folder-1".into(),
                    owner_email: "owner@example.com".into(),
                },
            ]
        );
        assert!(provisioner.calls().contains(&Call::VerifyDrive {
            drive_id: "created-drive-1".into(),
            owner_email: "owner@example.com".into(),
        }));
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

        // Downstream contract is unchanged: product.create is stamped for
        // exactly the folder the daemon provisioned and validated.
        assert_validated(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1")),
            )
            .await,
            "ledger-folder-1",
        );
        assert_eq!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("pasted-folder"))
            )
            .await,
            EventStoreFolderValidation::NoMatchingSelection
        );
    }

    #[tokio::test]
    async fn start_without_a_google_credential_reaches_no_provider() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner.clone(), probe.clone());

        let started = start(&app).await;
        assert_eq!(started["outcome"], "action_needed");
        assert!(provisioner.calls().is_empty());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert!(state.resource_selection_sessions.read().await.is_empty());
    }

    #[tokio::test]
    async fn start_without_the_drive_grant_requires_reconnect_and_reaches_no_provider() {
        for scope in [
            Some("https://www.googleapis.com/auth/drive.file"),
            Some("https://www.googleapis.com/auth/drive.readonly"),
            None,
        ] {
            let provisioner = Arc::new(ScriptedProvisioner::workspace());
            let probe = CountingProbe::in_drive("created-drive-1");
            let (app, state) = setup_app(provisioner.clone(), probe.clone());
            store_google_credential(&state, scope, Some(3600), Utc::now());

            let started = start(&app).await;
            assert_eq!(started["outcome"], "action_needed", "scope {scope:?}");
            assert_eq!(
                started["message"],
                crate::routes::GOOGLE_DRIVE_SCOPE_NOT_GRANTED_MESSAGE
            );
            assert!(provisioner.calls().is_empty());
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
            assert!(state.resource_selection_sessions.read().await.is_empty());
        }
    }

    #[tokio::test]
    async fn account_that_cannot_create_shared_drives_is_refused_without_fallback() {
        let mut scripted = ScriptedProvisioner::workspace();
        scripted.account = Ok(DriveAccount {
            email: "owner@personal.example".into(),
            can_create_drives: false,
        });
        let provisioner = Arc::new(scripted);
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner.clone(), probe.clone());
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());

        let started = start(&app).await;
        assert_eq!(started["outcome"], "started");
        let session_id = started["selection_session_id"].as_str().unwrap();
        let (_, projection) = status_of(&app, session_id).await;
        assert_eq!(projection["state"], "action_needed");
        assert!(projection["message"]
            .as_str()
            .unwrap()
            .contains("Google Workspace account that can create shared drives"));
        assert!(projection.get("resource").is_none());
        // Nothing was created or shared, and nothing can be stamped.
        assert_eq!(provisioner.calls(), vec![Call::Account]);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1"))
            )
            .await,
            EventStoreFolderValidation::NoMatchingSelection
        );
    }

    /// Local Google token-endpoint stub recording form bodies.
    async fn spawn_token_stub(
        status: StatusCode,
        body: serde_json::Value,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let recorded: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = recorded.clone();
        let response_body = body.to_string();
        let app = Router::new().route(
            "/token",
            post(move |request_body: String| {
                let sink = sink.clone();
                let response_body = response_body.clone();
                async move {
                    sink.lock().unwrap().push(request_body);
                    (
                        status,
                        [("content-type", "application/json")],
                        response_body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/token"), recorded)
    }

    fn legacy_env_config() -> bicameral_config::GoogleOAuthConfig {
        bicameral_config::GoogleOAuthConfig {
            client_id: "test-client-id".into(),
            client_secret: "test-client-secret".into(),
            redirect_uri: "http://localhost:3000/api/v1/connections/google/callback".into(),
            scopes: vec![DRIVE_SCOPE.into()],
        }
    }

    async fn app_with_expired_credential(
        token_status: StatusCode,
        token_body: serde_json::Value,
    ) -> (
        Router,
        Arc<ScriptedProvisioner>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let dir = tempfile::tempdir().unwrap();
        let audit = bicameral_audit::store::AuditStore::open(dir.path()).unwrap();
        std::mem::forget(dir);
        let (endpoint, recorded) = spawn_token_stub(token_status, token_body).await;
        let mut state = AppState::new(audit)
            .with_drive_resource_probe(probe)
            .with_drive_storage_provisioner(provisioner.clone());
        pair(&state, BRIDGE_TOKEN, chrono::Duration::hours(1));
        state.google_oauth_config = Some(legacy_env_config());
        state.google_oauth_allow_env_override = true;
        state.google_token_endpoint_override = Some(endpoint);
        store_google_credential(
            &state,
            Some(DRIVE_SCOPE),
            Some(3600),
            Utc::now() - chrono::Duration::hours(2),
        );
        let app = Router::new()
            .merge(resource_selection_routes())
            .with_state(state);
        (app, provisioner, recorded)
    }

    #[tokio::test]
    async fn expired_access_token_is_refreshed_before_provisioning() {
        let (app, provisioner, recorded) = app_with_expired_credential(
            StatusCode::OK,
            serde_json::json!({
                "access_token": "refreshed-access-token",
                "expires_in": 3599,
                "token_type": "Bearer"
            }),
        )
        .await;

        let started = start(&app).await;
        assert_eq!(started["outcome"], "started");
        let session_id = started["selection_session_id"].as_str().unwrap();
        let (_, projection) = status_of(&app, session_id).await;
        assert_eq!(projection["state"], "ready");

        let forms = recorded.lock().unwrap().clone();
        assert_eq!(forms.len(), 1);
        assert!(forms[0].contains("grant_type=refresh_token"));
        assert!(forms[0].contains("refresh_token=stored-refresh-token"));
        assert!(!provisioner.calls().is_empty());
    }

    #[tokio::test]
    async fn rejected_or_narrowed_refresh_requires_reconnect_and_reaches_no_provider() {
        for (status, body) in [
            (
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "invalid_grant"}),
            ),
            (
                StatusCode::OK,
                serde_json::json!({
                    "access_token": "narrow-access-token",
                    "expires_in": 3599,
                    "scope": "https://www.googleapis.com/auth/drive.file"
                }),
            ),
        ] {
            let (app, provisioner, _recorded) = app_with_expired_credential(status, body).await;
            let started = start(&app).await;
            assert_eq!(started["outcome"], "action_needed");
            assert!(provisioner.calls().is_empty());
        }
    }

    #[tokio::test]
    async fn unknown_or_expired_session_is_not_found() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner, probe);

        let (status, projection) = status_of(&app, "rsel-missing").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(projection["state"], "not_ready");

        let mut expired =
            test_session(Utc::now() - chrono::Duration::seconds(SELECTION_SESSION_TTL_SECONDS + 1));
        expired.outcome = SelectionOutcome::Ready(ready_descriptor("folder-abc"));
        state
            .resource_selection_sessions
            .write()
            .await
            .insert(expired.session_id.clone(), expired);
        let (status, projection) = status_of(&app, "rsel-1").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(projection.get("resource").is_none());
    }

    #[tokio::test]
    async fn picker_callback_surface_is_gone() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner.clone(), probe);
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());

        // A browser redirect carrying a folder id can no longer complete
        // anything: the path only resolves as an unknown session id.
        let (status, _) = request_json(
            &app,
            "GET",
            "/api/v1/setup/google/resource-selection/callback?state=s&code=c&picked_file_ids=folder-x",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request_json(
            &app,
            "POST",
            "/api/v1/setup/google/resource-selection/callback",
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(provisioner.calls().is_empty());
        assert_eq!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("folder-x"))
            )
            .await,
            EventStoreFolderValidation::NoMatchingSelection
        );
    }
    // ── Bridge-session guard, background run, single flight ────────

    #[tokio::test]
    async fn start_without_a_valid_bridge_session_is_rejected_before_any_side_effect() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner.clone(), probe.clone());
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());
        pair(&state, "expired-token", chrono::Duration::hours(-1));

        for (token, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("not-a-paired-token"), StatusCode::UNAUTHORIZED),
            (Some("expired-token"), StatusCode::FORBIDDEN),
        ] {
            let (status, json) = request_json_as(&app, "POST", START_URI, token).await;
            assert_eq!(status, expected, "token {token:?}");
            assert!(json.get("selection_session_id").is_none());
        }
        // Give any wrongly spawned run a chance to show itself.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(provisioner.calls().is_empty());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert!(state.resource_selection_sessions.read().await.is_empty());

        // The paired SPA is still served.
        let started = start(&app).await;
        assert_eq!(started["outcome"], "started");
    }

    #[tokio::test]
    async fn status_without_a_valid_bridge_session_never_returns_the_folder() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner, probe);
        let mut ready = test_session(Utc::now());
        ready.outcome = SelectionOutcome::Ready(ready_descriptor("folder-abc"));
        ready.bridge_session_token = BRIDGE_TOKEN.into();
        ready.cloud_account_id = "acct-test-123".into();
        state
            .resource_selection_sessions
            .write()
            .await
            .insert(ready.session_id.clone(), ready);
        let uri = "/api/v1/setup/google/resource-selection/rsel-1";

        // A different, valid pairing cannot read another pairing's session.
        pair(&state, "another-paired-token", chrono::Duration::hours(1));
        let (status, json) = request_json_as(&app, "GET", uri, Some("another-paired-token")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!json.to_string().contains("folder-abc"));

        for token in [None, Some("not-a-paired-token")] {
            let (status, json) = request_json_as(&app, "GET", uri, token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "token {token:?}");
            assert!(!json.to_string().contains("folder-abc"));
        }
        // An unknown session id is not distinguishable without a session.
        let (status, _) = request_json_as(
            &app,
            "GET",
            "/api/v1/setup/google/resource-selection/rsel-missing",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, json) = request_json_as(&app, "GET", uri, Some(BRIDGE_TOKEN)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["resource"]["folder_id"], "folder-abc");
    }

    #[tokio::test]
    async fn start_returns_a_pending_session_and_the_run_finishes_in_the_background() {
        let mut scripted = ScriptedProvisioner::workspace();
        scripted.pause = std::time::Duration::from_millis(40);
        let provisioner = Arc::new(scripted);
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner, probe);
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());

        let started = start_without_waiting(&app).await;
        assert_eq!(started["outcome"], "started");
        let session_id = started["selection_session_id"].as_str().unwrap();

        // The response does not wait for Google: the session is in flight
        // and cannot validate a create yet.
        let (status, projection) = status_of(&app, session_id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(projection["state"], "pending_selection");
        assert!(projection.get("resource").is_none());
        assert_eq!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1"))
            )
            .await,
            EventStoreFolderValidation::NoMatchingSelection
        );

        let projection = settle(&app, session_id).await;
        assert_eq!(projection["state"], "ready");
        assert_validated(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1")),
            )
            .await,
            "ledger-folder-1",
        );
    }

    #[tokio::test]
    async fn overlapping_starts_create_exactly_one_shared_drive() {
        let mut scripted = ScriptedProvisioner::workspace();
        // Without serialization both runs would list no drive and each
        // would create one while the other is paused.
        scripted.pause = std::time::Duration::from_millis(30);
        let provisioner = Arc::new(scripted);
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner.clone(), probe);
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());

        let first = start_without_waiting(&app).await;
        let second = start_without_waiting(&app).await;
        let first_id = first["selection_session_id"].as_str().unwrap();
        let second_id = second["selection_session_id"].as_str().unwrap();
        assert_ne!(first_id, second_id);

        assert_eq!(settle(&app, first_id).await["state"], "ready");
        assert_eq!(settle(&app, second_id).await["state"], "ready");

        let calls = provisioner.calls();
        let creates = calls
            .iter()
            .filter(|call| matches!(call, Call::CreateDrive { .. }))
            .count();
        assert_eq!(creates, 1, "calls: {calls:?}");
        // The second run found the recorded drive instead of listing.
        assert!(calls.contains(&Call::GetDrive("created-drive-1".into())));
        let folders: Vec<&Call> = calls
            .iter()
            .filter(|call| matches!(call, Call::CreateFolder { .. }))
            .collect();
        assert_eq!(folders.len(), 2);
        assert!(folders.iter().all(|call| matches!(
            call,
            Call::CreateFolder { drive_id, .. } if drive_id == "created-drive-1"
        )));
    }

    #[tokio::test]
    async fn a_crashed_run_is_recorded_as_a_failure_and_validates_nothing() {
        let mut scripted = ScriptedProvisioner::workspace();
        scripted.panic_on_account = true;
        let provisioner = Arc::new(scripted);
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner, probe);
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());

        let started = start(&app).await;
        let session_id = started["selection_session_id"].as_str().unwrap();
        let (_, projection) = status_of(&app, session_id).await;
        assert_eq!(projection["state"], "not_ready");
        assert_eq!(projection["message"], PROVISIONING_STOPPED_MESSAGE);
        assert!(projection.get("resource").is_none());
        assert_eq!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1"))
            )
            .await,
            EventStoreFolderValidation::NoMatchingSelection
        );

        // The lock was released: a later run on the same daemon proceeds.
        assert!(state.drive_provisioning_lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn a_recorded_outcome_is_never_overwritten() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let probe = CountingProbe::in_drive("created-drive-1");
        let (_app, state) = setup_app(provisioner, probe);
        let mut session = test_session(Utc::now());
        session.outcome = SelectionOutcome::Failed {
            state: ProviderResourceState::NotReady,
            message: "first".into(),
        };
        state
            .resource_selection_sessions
            .write()
            .await
            .insert(session.session_id.clone(), session);

        record_outcome(
            &state,
            "rsel-1",
            SelectionOutcome::Ready(ready_descriptor("folder-abc")),
            Some("owner@example.com".into()),
        )
        .await;
        assert_eq!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("folder-abc"))
            )
            .await,
            EventStoreFolderValidation::NoMatchingSelection
        );
    }

    // ── Readiness binding and revalidation before the first canonical write ──

    /// Provision through the real route and return the state with a Ready
    /// selection for `ledger-folder-1` bound to the test pairing.
    async fn ready_state(provisioner: Arc<ScriptedProvisioner>) -> AppState {
        let probe = CountingProbe::in_drive("created-drive-1");
        let (app, state) = setup_app(provisioner, probe);
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());
        let started = start(&app).await;
        let session_id = started["selection_session_id"].as_str().unwrap();
        let (_, projection) = status_of(&app, session_id).await;
        assert_eq!(projection["state"], "ready");
        let session = state
            .resource_selection_sessions
            .read()
            .await
            .get(session_id)
            .cloned()
            .unwrap();
        assert_eq!(
            session.owner_google_account.as_deref(),
            Some("owner@example.com")
        );
        assert_eq!(session.bridge_session_token, BRIDGE_TOKEN);
        state
    }

    #[tokio::test]
    async fn create_revalidates_the_folder_for_the_same_google_identity() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let state = ready_state(provisioner.clone()).await;
        let before = provisioner.calls().len();
        assert_validated(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1")),
            )
            .await,
            "ledger-folder-1",
        );
        let revalidation = provisioner.calls()[before..].to_vec();
        assert_eq!(revalidation.first(), Some(&Call::Account));
        assert!(revalidation.contains(&Call::VerifyFolder {
            folder_id: "ledger-folder-1".into(),
            owner_email: "owner@example.com".into(),
        }));
        assert!(revalidation.contains(&Call::VerifyDrive {
            drive_id: "created-drive-1".into(),
            owner_email: "owner@example.com".into(),
        }));
    }

    #[tokio::test]
    async fn a_ready_selection_authorizes_one_product_create_and_its_retries() {
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let state = ready_state(provisioner.clone()).await;
        let bridge = paired_bridge(&state).await;
        let validate = |key: &'static str| {
            let state = state.clone();
            let bridge = bridge.clone();
            async move {
                validated_event_store_folder(
                    &state,
                    &bridge,
                    &create_command_with_key(Some("ledger-folder-1"), key),
                )
                .await
            }
        };
        assert_validated(validate("create-1").await, "ledger-folder-1");
        // A retry of the same create (same idempotency key) is revalidated
        // and allowed again.
        let before = provisioner.calls().len();
        assert_validated(validate("create-1").await, "ledger-folder-1");
        assert!(provisioner.calls().len() > before, "a retry is revalidated");
        // A different create cannot reuse the selection, and is refused
        // before any provider call.
        let before = provisioner.calls().len();
        assert!(matches!(
            validate("create-2").await,
            EventStoreFolderValidation::Refused {
                state: ProviderResourceState::ActionNeeded,
                ..
            }
        ));
        assert_eq!(provisioner.calls().len(), before);
    }

    #[tokio::test]
    async fn a_failed_revalidation_does_not_claim_the_selection() {
        let state = ready_state(Arc::new(ScriptedProvisioner::workspace())).await;
        let bridge = paired_bridge(&state).await;
        let mut broken = ScriptedProvisioner::workspace();
        broken.account = Ok(DriveAccount {
            email: "someone-else@example.com".into(),
            can_create_drives: true,
        });
        let mut drifted = state.clone();
        drifted.drive_storage_provisioner = Arc::new(broken);
        assert!(matches!(
            validated_event_store_folder(
                &drifted,
                &bridge,
                &create_command_with_key(Some("ledger-folder-1"), "create-1")
            )
            .await,
            EventStoreFolderValidation::Refused { .. }
        ));
        // The unclaimed selection is still usable once the drift is fixed.
        assert_validated(
            validated_event_store_folder(
                &state,
                &bridge,
                &create_command_with_key(Some("ledger-folder-1"), "create-2"),
            )
            .await,
            "ledger-folder-1",
        );
    }

    #[tokio::test]
    async fn credential_replaced_after_selection_refuses_the_create() {
        let state = ready_state(Arc::new(ScriptedProvisioner::workspace())).await;
        let mut replaced = ScriptedProvisioner::workspace();
        replaced.account = Ok(DriveAccount {
            email: "attacker@example.com".into(),
            can_create_drives: true,
        });
        let replaced = Arc::new(replaced);
        let mut state = state;
        state.drive_storage_provisioner = replaced.clone();
        assert!(matches!(
            validated_event_store_folder(
                &state,
                &paired_bridge(&state).await,
                &create_command(Some("ledger-folder-1"))
            )
            .await,
            EventStoreFolderValidation::Refused {
                state: ProviderResourceState::ActionNeeded,
                ..
            }
        ));
        // Nothing about the folder is consulted for the wrong identity.
        assert_eq!(replaced.calls(), vec![Call::Account]);
    }

    #[tokio::test]
    async fn acl_or_organizer_drift_after_provisioning_refuses_the_create() {
        let state = ready_state(Arc::new(ScriptedProvisioner::workspace())).await;
        let mut acl_drift = ScriptedProvisioner::workspace();
        acl_drift.verify = Err(
            crate::google_drive_provisioning::DriveProvisionError::Provider {
                safe_message: "Ledger folder has an unexpected direct permission.".into(),
            },
        );
        let mut organizer_drift = ScriptedProvisioner::workspace();
        organizer_drift.drive_acl = Err(
            crate::google_drive_provisioning::DriveProvisionError::Provider {
                safe_message:
                    "Shared Drive contains an organizer outside the Product owner identity.".into(),
            },
        );
        for drifted in [acl_drift, organizer_drift] {
            let mut state = state.clone();
            state.drive_storage_provisioner = Arc::new(drifted);
            assert!(matches!(
                validated_event_store_folder(
                    &state,
                    &paired_bridge(&state).await,
                    &create_command(Some("ledger-folder-1"))
                )
                .await,
                EventStoreFolderValidation::Refused { .. }
            ));
        }
    }

    #[tokio::test]
    async fn another_pairing_cannot_carry_a_ready_selection_into_create() {
        let state = ready_state(Arc::new(ScriptedProvisioner::workspace())).await;
        pair(&state, "another-paired-token", chrono::Duration::hours(1));
        let other = state
            .hosted_bridge_sessions
            .read()
            .await
            .get("another-paired-token")
            .cloned()
            .unwrap();
        assert_eq!(
            validated_event_store_folder(&state, &other, &create_command(Some("ledger-folder-1")))
                .await,
            EventStoreFolderValidation::NoMatchingSelection
        );
    }

    const SELECT_URI: &str = "/api/v1/setup/google/resource-selection/select-drive";

    async fn post_body(
        app: &Router,
        uri: &str,
        token: Option<&str>,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("x-bridge-session-token", token);
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 16384).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn select_drive_route_is_paired_only_and_requires_explicit_confirmation() {
        use crate::google_drive_provisioning::{load_hint, store_hint, DriveStorageHint};
        let provisioner = Arc::new(ScriptedProvisioner::workspace());
        let requested_at = Utc::now() - chrono::Duration::minutes(2);
        let lost = crate::google_drive_provisioning::SharedDriveFacts {
            created_time: Some(requested_at + chrono::Duration::seconds(3)),
            ..crate::google_drive_provisioning::test_support::drive("lost-drive")
        };
        provisioner.drives.lock().unwrap().push(lost.clone());
        provisioner.listed.lock().unwrap().push(lost);
        let (app, state) = setup_app(provisioner.clone(), CountingProbe::in_drive("lost-drive"));
        store_google_credential(&state, Some(DRIVE_SCOPE), Some(3600), Utc::now());
        store_hint(
            state.secrets_store.as_ref(),
            "owner@example.com",
            &DriveStorageHint {
                shared_drive_id: None,
                create_request_id: Some("req-lost".into()),
                create_requested_at: Some(requested_at),
                owner_selected_at: None,
                create_conflict_observed_at: Some(requested_at),
            },
        )
        .unwrap();
        let body = r#"{"shared_drive_id":"lost-drive","owner_confirms_selection":true}"#;

        for token in [None, Some("not-a-paired-token")] {
            let (status, _) = post_body(&app, SELECT_URI, token, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, _) = post_body(&app, SELECT_URI, None, "not json").await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "401 precedes body parsing"
        );
        assert!(
            provisioner.calls().is_empty(),
            "unpaired calls reach no provider"
        );
        let (status, _) = post_body(
            &app,
            SELECT_URI,
            Some(BRIDGE_TOKEN),
            r#"{"shared_drive_id":"lost-drive","owner_confirms_selection":true,"adopt_by_name":true}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Without explicit confirmation the selection is not made.
        for unconfirmed in [
            r#"{"shared_drive_id":"lost-drive"}"#,
            r#"{"shared_drive_id":"lost-drive","owner_confirms_selection":false}"#,
        ] {
            let (status, _) = post_body(&app, SELECT_URI, Some(BRIDGE_TOKEN), unconfirmed).await;
            assert_ne!(status, StatusCode::OK, "{unconfirmed}");
        }
        assert!(
            provisioner.calls().is_empty(),
            "unconfirmed requests reach no provider"
        );

        let (status, json) = post_body(&app, SELECT_URI, Some(BRIDGE_TOKEN), body).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let hint = load_hint(state.secrets_store.as_ref(), "owner@example.com").unwrap();
        assert_eq!(hint.shared_drive_id.as_deref(), Some("lost-drive"));
        assert_eq!(hint.create_request_id, None);
        assert!(hint.owner_selected_at.is_some());
        assert!(!provisioner
            .calls()
            .iter()
            .any(|call| matches!(call, Call::CreateDrive { .. } | Call::CreateFolder { .. })));
    }
}
