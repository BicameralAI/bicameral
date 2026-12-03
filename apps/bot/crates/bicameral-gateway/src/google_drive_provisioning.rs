//! Daemon-side provisioning of Google Drive Product storage (ARCH-0007
//! Decision 2, #50).
//!
//! On explicit owner action the daemon creates a ledger folder, disables
//! inherited permissions, and verifies limited access before marking it Ready.
//! It never grants the owner's Workspace domain rights. The authenticated
//! owner retains organizer access; additional members require a separately
//! authenticated canonical Product-membership grant and revocation pathway.
//!
//! Authority boundary: provisioning yields a folder candidate only. The
//! caller still validates the folder through the Drive metadata probe
//! before it can become `Ready`, and Drive access is never Product
//! membership. A `Ready` result is a point-in-time observation: the
//! hosted create path re-runs [`revalidate_ledger_folder`] against the
//! currently connected Google identity before the first canonical write.
//!
//! Known limitation: every provisioning attempt creates a new ledger
//! folder. An attempt that is abandoned before `product.create` leaves an
//! empty folder behind in the Shared Drive; nothing cleans those up.

use crate::google_resource_selection::{
    probe_error_state, validate_folder_metadata, DriveResourceProbe, SelectionOutcome,
};
use bicameral_api::provider_resource::{ProviderResourceDescriptor, ProviderResourceState};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

/// Name given to a Shared Drive this daemon creates for Bicameral Product
/// ledgers. It is a display label only: Shared Drive names are not unique
/// and are never used to select, adopt or bind a drive.
pub const BICAMERAL_SHARED_DRIVE_NAME: &str = "Bicameral";

/// Secrets-store key for the non-secret provisioning hints. Stored next to
/// the Google connection credential because that store is the daemon's
/// durable, already-injected operator-local state; the value carries no
/// token material.
pub const DRIVE_STORAGE_HINTS_KEY: &str = "drive_storage_hints_v1";

/// Safe facts about the connected Google account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveAccount {
    pub email: String,
    pub can_create_drives: bool,
}

/// Safe facts about one Shared Drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDriveFacts {
    pub id: String,
    pub name: String,
    pub can_add_children: bool,
    pub can_share: bool,
    /// `createdTime` as reported by Drive, when present and well formed.
    pub created_time: Option<DateTime<Utc>>,
}

impl SharedDriveFacts {
    fn usable(&self) -> bool {
        self.can_add_children && self.can_share
    }
}

/// One direct permission observed on a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectPermission {
    pub id: String,
    /// Drive permission type: `user`, `group`, `domain` or `anyone`.
    pub kind: String,
    pub role: String,
    /// Normalized email for `user`/`group` permissions.
    pub email: Option<String>,
}

/// Typed provisioning failures. Never carries token material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveProvisionError {
    /// Credential rejected by the provider (401).
    CredentialRejected,
    /// The provider understood the request and refused it (403): admin
    /// policy, missing capability, or a sharing restriction.
    Refused,
    /// `drives.create` answered 409: a drive already exists for this
    /// request id.
    AlreadyExists,
    /// Provider returned an error outside the classes above.
    Provider { safe_message: String },
    /// Transport-level failure reaching the provider.
    Network { safe_message: String },
    /// A mutating request may have taken effect but its result could not be
    /// confirmed (lost/unreadable response, 5xx after send, or a readback that
    /// does not match). Callers must treat the provider state as unknown and
    /// reconcile it; they must never assume that nothing changed.
    Unresolved { safe_message: String },
}

pub type ProvisionFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, DriveProvisionError>> + Send + 'a>>;

/// Injected Drive transport for provisioning.
///
/// The live implementation calls the Drive REST API; tests inject
/// deterministic doubles. The access token flows through this boundary
/// transiently and must never be logged or stored by implementations.
pub trait DriveStorageProvisioner: Send + Sync {
    /// `about.get`: account email and whether it may create Shared Drives.
    fn account<'a>(&'a self, access_token: &'a str) -> ProvisionFuture<'a, DriveAccount>;

    /// `drives.get`: `None` when the drive is gone or not visible.
    fn get_shared_drive<'a>(
        &'a self,
        access_token: &'a str,
        drive_id: &'a str,
    ) -> ProvisionFuture<'a, Option<SharedDriveFacts>>;

    /// `drives.list` filtered to an exact name. Provisioning never adopts a
    /// drive from this listing; owner selection uses it only to refuse an
    /// ambiguous choice. A listing that may be incomplete is an error.
    fn find_shared_drives_by_name<'a>(
        &'a self,
        access_token: &'a str,
        name: &'a str,
    ) -> ProvisionFuture<'a, Vec<SharedDriveFacts>>;

    /// `drives.create` with an idempotency `requestId`.
    fn create_shared_drive<'a>(
        &'a self,
        access_token: &'a str,
        name: &'a str,
        request_id: &'a str,
    ) -> ProvisionFuture<'a, SharedDriveFacts>;

    /// `files.create` for one folder at the root of a Shared Drive.
    /// Returns the new folder id.
    fn create_folder<'a>(
        &'a self,
        access_token: &'a str,
        drive_id: &'a str,
        name: &'a str,
    ) -> ProvisionFuture<'a, String>;

    /// A Shared Drive organizer can always bypass limited folder inheritance.
    /// Require the connected owner to be its only privileged member before
    /// provisioning, and again before reporting Ready.
    fn verify_shared_drive_organizers<'a>(
        &'a self,
        access_token: &'a str,
        drive_id: &'a str,
        owner_email: &'a str,
    ) -> ProvisionFuture<'a, ()>;

    /// Limit a newly created ledger folder: inherited Workspace/Drive access
    /// cannot grant content access. Organizer access remains per Google policy.
    fn limit_folder_access<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
    ) -> ProvisionFuture<'a, ()>;

    /// Read back the effective limited-access flag before any Product setup
    /// can report Ready. A 200/empty child listing is NOT verification.
    fn verify_limited_folder<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        owner_email: &'a str,
    ) -> ProvisionFuture<'a, ()>;

    /// Individual user permission capability for a future, *canonically*
    /// authorized member grant. Not authority itself; do not call from a
    /// browser, domain match or unsigned Join ticket.
    fn grant_member_access<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        member_email: &'a str,
    ) -> ProvisionFuture<'a, String>;

    /// Every *direct* (non-inherited) permission on a folder, fully
    /// enumerated. Inherited entries (Shared Drive membership, organizers)
    /// are excluded here and audited by `verify_shared_drive_organizers`.
    /// Fails closed on malformed entries, origins or pagination.
    fn list_direct_permissions<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
    ) -> ProvisionFuture<'a, Vec<DirectPermission>>;

    /// Confirm the live identity and scope of a ledger folder: exactly this
    /// folder id, a folder, explicitly not trashed, limited access enabled
    /// (`inheritedPermissionsDisabled == true`), and located in exactly
    /// `drive_id`. Anything else, or anything unreported, fails closed.
    fn confirm_ledger_folder<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        drive_id: &'a str,
    ) -> ProvisionFuture<'a, ()>;

    /// Remove a direct permission previously bound to a canonical member.
    /// Revocation is not complete until effective access is checked again.
    /// An already-absent permission (404) is reported as success; the caller
    /// still verifies the folder ACL afterwards.
    fn revoke_member_access<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        permission_id: &'a str,
    ) -> ProvisionFuture<'a, ()>;
}

// ── Live Drive REST transport ─────────────────────────────────────

/// Canonical Drive v3 REST base.
pub const GOOGLE_DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";

const DRIVE_CAPABILITY_FIELDS: &str = "id,name,createdTime,capabilities(canAddChildren,canShare)";

/// Upper bound for one Drive provisioning request. Provisioning makes up
/// to about a dozen sequential calls; a single stalled call must fail the
/// run with a typed message instead of holding the provisioning lock.
pub const DRIVE_PROVISION_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Permission grantee types Drive documents; anything else is unclassifiable.
const DIRECT_PERMISSION_TYPES: [&str; 4] = ["user", "group", "domain", "anyone"];

/// Upper bound on permission pages read in one enumeration.
const PERMISSION_PAGE_BUDGET: usize = 50;

/// Live Drive REST provisioner.
pub struct HttpDriveStorageProvisioner {
    client: reqwest::Client,
    base_url: String,
}

impl HttpDriveStorageProvisioner {
    pub fn new(client: reqwest::Client) -> Self {
        Self::with_base_url(client, GOOGLE_DRIVE_API_BASE)
    }

    /// Point the transport at another origin. Production always uses
    /// [`GOOGLE_DRIVE_API_BASE`]; contract tests target a local stub.
    pub fn with_base_url(client: reqwest::Client, base_url: impl Into<String>) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        access_token: &str,
    ) -> Result<reqwest::Response, DriveProvisionError> {
        request
            .bearer_auth(access_token)
            .timeout(DRIVE_PROVISION_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|_| DriveProvisionError::Network {
                safe_message: "Could not reach Google Drive.".into(),
            })
    }

    /// `files.get` limited-access metadata for one folder; fails unless the
    /// provider positively confirms the exact folder is a limited folder.
    async fn confirm_limited_metadata(
        &self,
        access_token: &str,
        folder_id: &str,
    ) -> Result<(), DriveProvisionError> {
        let request = self
            .client
            .get(format!("{}/files/{}", self.base_url, folder_id))
            .query(&[
                ("supportsAllDrives", "true"),
                (
                    "fields",
                    "id,mimeType,trashed,inheritedPermissionsDisabled,capabilities(canListChildren)",
                ),
            ]);
        let response = self.send(request, access_token).await?;
        if response.status().as_u16() != 200 {
            return Err(status_error(response.status().as_u16()));
        }
        let metadata = read_json(response).await?;
        if metadata["id"].as_str() != Some(folder_id)
            || metadata["mimeType"].as_str()
                != Some(crate::google_resource_selection::DRIVE_FOLDER_MIME_TYPE)
            || metadata["trashed"].as_bool() == Some(true)
            || metadata["inheritedPermissionsDisabled"].as_bool() != Some(true)
            || metadata["capabilities"]["canListChildren"].as_bool() != Some(true)
        {
            return Err(DriveProvisionError::Provider {
                safe_message: "Google Drive did not confirm limited ledger-folder access.".into(),
            });
        }
        Ok(())
    }
}

fn status_error(status: u16) -> DriveProvisionError {
    match status {
        401 => DriveProvisionError::CredentialRejected,
        403 => DriveProvisionError::Refused,
        409 => DriveProvisionError::AlreadyExists,
        status => DriveProvisionError::Provider {
            safe_message: format!("Google Drive returned status {status}."),
        },
    }
}

/// Status mapping for a mutating call whose effect may already have been
/// applied: a transport failure or a 5xx after the request was sent leaves
/// provider state unknown.
fn mutation_status_error(status: u16) -> DriveProvisionError {
    if status >= 500 {
        DriveProvisionError::Unresolved {
            safe_message: format!(
                "Google Drive returned status {status}; the change may or may not have applied."
            ),
        }
    } else {
        status_error(status)
    }
}

fn mutation_transport_error(error: DriveProvisionError) -> DriveProvisionError {
    match error {
        DriveProvisionError::Network { .. } => DriveProvisionError::Unresolved {
            safe_message: "Google Drive did not answer; the change may or may not have applied."
                .into(),
        },
        other => other,
    }
}

async fn read_json(response: reqwest::Response) -> Result<serde_json::Value, DriveProvisionError> {
    response
        .json()
        .await
        .map_err(|_| DriveProvisionError::Provider {
            safe_message: "Google Drive returned an unreadable response.".into(),
        })
}

/// Interpret a permission-list page token. Only an *absent* token ends the
/// list. A present but non-string or empty token is malformed, and a token
/// already seen in this enumeration is a cycle; both fail closed so a
/// partial listing is never mistaken for a complete one.
fn next_page_token(
    page: &serde_json::Value,
    seen: &mut BTreeSet<String>,
) -> Result<Option<String>, DriveProvisionError> {
    match page.get("nextPageToken") {
        None => Ok(None),
        Some(serde_json::Value::String(token)) if !token.is_empty() => {
            if seen.insert(token.clone()) {
                Ok(Some(token.clone()))
            } else {
                Err(DriveProvisionError::Provider {
                    safe_message: "Google Drive repeated a permission page.".into(),
                })
            }
        }
        Some(_) => Err(DriveProvisionError::Provider {
            safe_message: "Google Drive returned a malformed permission page token.".into(),
        }),
    }
}

/// Drive permission roles that confer Shared Drive management or content
/// organization rights. Any such member other than the Product owner can
/// reach content in limited-access folders, so it blocks storage readiness.
const PRIVILEGED_DRIVE_ROLES: &[&str] = &["owner", "organizer", "fileOrganizer"];
/// Drive permission roles that, under a limited-access ledger folder, cannot
/// reach the folder's content through inheritance.
const NON_PRIVILEGED_DRIVE_ROLES: &[&str] = &["writer", "commenter", "reader"];

fn drive_facts(json: &serde_json::Value) -> Result<SharedDriveFacts, DriveProvisionError> {
    let id = json["id"].as_str().unwrap_or_default();
    if id.trim().is_empty() {
        return Err(DriveProvisionError::Provider {
            safe_message: "Google Drive returned a shared drive without an id.".into(),
        });
    }
    Ok(SharedDriveFacts {
        id: id.to_string(),
        name: json["name"].as_str().unwrap_or_default().to_string(),
        can_add_children: json["capabilities"]["canAddChildren"]
            .as_bool()
            .unwrap_or(false),
        can_share: json["capabilities"]["canShare"].as_bool().unwrap_or(false),
        created_time: json["createdTime"]
            .as_str()
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|time| time.with_timezone(&Utc)),
    })
}

impl DriveStorageProvisioner for HttpDriveStorageProvisioner {
    fn account<'a>(&'a self, access_token: &'a str) -> ProvisionFuture<'a, DriveAccount> {
        Box::pin(async move {
            let request = self
                .client
                .get(format!("{}/about", self.base_url))
                .query(&[("fields", "user(emailAddress),canCreateDrives")]);
            let response = self.send(request, access_token).await?;
            if response.status().as_u16() != 200 {
                return Err(status_error(response.status().as_u16()));
            }
            let json = read_json(response).await?;
            Ok(DriveAccount {
                email: json["user"]["emailAddress"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                can_create_drives: json["canCreateDrives"].as_bool().unwrap_or(false),
            })
        })
    }

    fn get_shared_drive<'a>(
        &'a self,
        access_token: &'a str,
        drive_id: &'a str,
    ) -> ProvisionFuture<'a, Option<SharedDriveFacts>> {
        Box::pin(async move {
            let request = self
                .client
                .get(format!("{}/drives/{}", self.base_url, drive_id))
                .query(&[("fields", DRIVE_CAPABILITY_FIELDS)]);
            let response = self.send(request, access_token).await?;
            match response.status().as_u16() {
                200 => {
                    let facts = drive_facts(&read_json(response).await?)?;
                    if facts.id != drive_id {
                        return Err(DriveProvisionError::Provider {
                            safe_message: "Google Drive returned a different shared drive.".into(),
                        });
                    }
                    Ok(Some(facts))
                }
                404 => Ok(None),
                status => Err(status_error(status)),
            }
        })
    }

    fn find_shared_drives_by_name<'a>(
        &'a self,
        access_token: &'a str,
        name: &'a str,
    ) -> ProvisionFuture<'a, Vec<SharedDriveFacts>> {
        Box::pin(async move {
            // Drive query strings quote with `'`; escape `\` and `'`.
            let escaped = name.replace('\\', "\\\\").replace('\'', "\\'");
            let fields = format!("nextPageToken,drives({DRIVE_CAPABILITY_FIELDS})");
            let request = self
                .client
                .get(format!("{}/drives", self.base_url))
                .query(&[
                    ("q", format!("name = '{escaped}'").as_str()),
                    ("pageSize", "100"),
                    ("fields", fields.as_str()),
                ]);
            let response = self.send(request, access_token).await?;
            if response.status().as_u16() != 200 {
                return Err(status_error(response.status().as_u16()));
            }
            let json = read_json(response).await?;
            // A further page means the listing is not complete; anything
            // that relies on it (ambiguity refusal) must not see a partial set.
            if json
                .get("nextPageToken")
                .is_some_and(|token| !token.is_null())
            {
                return Err(DriveProvisionError::Provider {
                    safe_message: "Google Drive listed more shared drives with the Bicameral \
                                   name than can be checked."
                        .into(),
                });
            }
            json["drives"]
                .as_array()
                .ok_or_else(|| DriveProvisionError::Provider {
                    safe_message: "Google Drive did not list shared drives.".into(),
                })?
                .iter()
                .map(drive_facts)
                .collect()
        })
    }

    fn create_shared_drive<'a>(
        &'a self,
        access_token: &'a str,
        name: &'a str,
        request_id: &'a str,
    ) -> ProvisionFuture<'a, SharedDriveFacts> {
        Box::pin(async move {
            let request = self
                .client
                .post(format!("{}/drives", self.base_url))
                .query(&[
                    ("requestId", request_id),
                    ("fields", DRIVE_CAPABILITY_FIELDS),
                ])
                .json(&serde_json::json!({ "name": name }));
            // A lost create is recovered through the persisted request id,
            // so transport failures keep their ordinary classification here.
            let response = self.send(request, access_token).await?;
            if response.status().as_u16() != 200 {
                return Err(status_error(response.status().as_u16()));
            }
            drive_facts(&read_json(response).await?)
        })
    }

    fn create_folder<'a>(
        &'a self,
        access_token: &'a str,
        drive_id: &'a str,
        name: &'a str,
    ) -> ProvisionFuture<'a, String> {
        Box::pin(async move {
            let request = self
                .client
                .post(format!("{}/files", self.base_url))
                .query(&[("supportsAllDrives", "true"), ("fields", "id")])
                .json(&serde_json::json!({
                    "name": name,
                    "mimeType": crate::google_resource_selection::DRIVE_FOLDER_MIME_TYPE,
                    "parents": [drive_id],
                }));
            let response = self.send(request, access_token).await?;
            if response.status().as_u16() != 200 {
                return Err(status_error(response.status().as_u16()));
            }
            let json = read_json(response).await?;
            match json["id"].as_str().filter(|id| !id.trim().is_empty()) {
                Some(id) => Ok(id.to_string()),
                None => Err(DriveProvisionError::Provider {
                    safe_message: "Google Drive returned a folder without an id.".into(),
                }),
            }
        })
    }

    fn verify_shared_drive_organizers<'a>(
        &'a self,
        access_token: &'a str,
        drive_id: &'a str,
        owner_email: &'a str,
    ) -> ProvisionFuture<'a, ()> {
        Box::pin(async move {
            let owner_email =
                validated_member_email(owner_email).ok_or(DriveProvisionError::Refused)?;
            let mut page_token: Option<String> = None;
            let mut seen_tokens = BTreeSet::new();
            let mut owner_is_organizer = false;
            for _ in 0..PERMISSION_PAGE_BUDGET {
                let mut request = self
                    .client
                    .get(format!("{}/files/{}/permissions", self.base_url, drive_id))
                    .query(&[
                        ("supportsAllDrives", "true"),
                        ("pageSize", "100"),
                        (
                            "fields",
                            "nextPageToken,permissions(type,role,emailAddress)",
                        ),
                    ]);
                if let Some(token) = &page_token {
                    request = request.query(&[("pageToken", token.as_str())]);
                }
                let response = self.send(request, access_token).await?;
                if response.status().as_u16() != 200 {
                    return Err(status_error(response.status().as_u16()));
                }
                let json = read_json(response).await?;
                let permissions = json["permissions"].as_array().ok_or_else(|| {
                    DriveProvisionError::Provider {
                        safe_message: "Google Drive did not enumerate Shared Drive organizers."
                            .into(),
                    }
                })?;
                for permission in permissions {
                    let role = permission["role"].as_str().unwrap_or_default();
                    if PRIVILEGED_DRIVE_ROLES.contains(&role) {
                        let is_owner = permission["type"].as_str() == Some("user")
                            && permission["emailAddress"].as_str().is_some_and(|email| {
                                email.trim().eq_ignore_ascii_case(&owner_email)
                            });
                        if !is_owner {
                            return Err(DriveProvisionError::Provider {
                                safe_message: "Shared Drive contains an organizer outside the Product owner identity.".into(),
                            });
                        }
                        if role == "organizer" {
                            owner_is_organizer = true;
                        }
                    } else if !NON_PRIVILEGED_DRIVE_ROLES.contains(&role) {
                        // Missing or unrecognized role: cannot be classified,
                        // so it cannot be proven non-privileged.
                        return Err(DriveProvisionError::Provider {
                            safe_message:
                                "Google Drive returned a Shared Drive permission that could not be classified."
                                    .into(),
                        });
                    }
                }
                match next_page_token(&json, &mut seen_tokens)? {
                    Some(next) => page_token = Some(next),
                    None if owner_is_organizer => return Ok(()),
                    None => {
                        return Err(DriveProvisionError::Provider {
                            safe_message:
                                "Google Drive did not confirm the Product owner as sole organizer."
                                    .into(),
                        })
                    }
                }
            }
            Err(DriveProvisionError::Provider {
                safe_message: "Shared Drive permission enumeration exceeded the safety limit."
                    .into(),
            })
        })
    }

    fn limit_folder_access<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
    ) -> ProvisionFuture<'a, ()> {
        Box::pin(async move {
            let request = self
                .client
                .patch(format!("{}/files/{}", self.base_url, folder_id))
                .query(&[
                    ("supportsAllDrives", "true"),
                    ("fields", "inheritedPermissionsDisabled"),
                ])
                .json(&serde_json::json!({"inheritedPermissionsDisabled": true}));
            let response = self.send(request, access_token).await?;
            if response.status().as_u16() != 200 {
                return Err(status_error(response.status().as_u16()));
            }
            // A successful PATCH alone is not proof of effective limited access.
            Ok(())
        })
    }

    fn verify_limited_folder<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        owner_email: &'a str,
    ) -> ProvisionFuture<'a, ()> {
        Box::pin(async move {
            let owner_email =
                validated_member_email(owner_email).ok_or(DriveProvisionError::Refused)?;
            self.confirm_limited_metadata(access_token, folder_id)
                .await?;
            // A limited folder can still have *direct* grants. Enumerate them
            // rather than assuming that inheritedPermissionsDisabled=true
            // excludes a manually added domain/group/public permission.
            // On a newly provisioned folder only the authenticated owner may
            // appear directly; organizer permissions inherited from the Shared
            // Drive are Google's unavoidable privileged-access exception and
            // are audited separately by `verify_shared_drive_organizers`.
            let mut page_token: Option<String> = None;
            let mut seen_tokens = BTreeSet::new();
            for _ in 0..PERMISSION_PAGE_BUDGET {
                let mut request = self.client
                    .get(format!("{}/files/{}/permissions", self.base_url, folder_id))
                    .query(&[
                        ("supportsAllDrives", "true"),
                        ("pageSize", "100"),
                        ("fields", "nextPageToken,permissions(type,role,emailAddress,permissionDetails(inherited))"),
                    ]);
                if let Some(token) = &page_token {
                    request = request.query(&[("pageToken", token.as_str())]);
                }
                let response = self.send(request, access_token).await?;
                if response.status().as_u16() != 200 {
                    return Err(status_error(response.status().as_u16()));
                }
                let json = read_json(response).await?;
                let permissions = json["permissions"].as_array().ok_or_else(|| {
                    DriveProvisionError::Provider {
                        safe_message: "Google Drive did not enumerate folder permissions.".into(),
                    }
                })?;
                for permission in permissions {
                    let details = permission["permissionDetails"]
                        .as_array()
                        .filter(|details| !details.is_empty())
                        .ok_or_else(|| DriveProvisionError::Provider {
                            safe_message: "Google Drive omitted folder permission origins.".into(),
                        })?;
                    let direct = details
                        .iter()
                        .any(|d| d["inherited"].as_bool() == Some(false));
                    if details.iter().any(|d| d["inherited"].as_bool().is_none())
                        || (direct
                            && (permission["type"].as_str() != Some("user")
                                || !permission["emailAddress"].as_str().is_some_and(|email| {
                                    email.trim().eq_ignore_ascii_case(&owner_email)
                                })))
                    {
                        return Err(DriveProvisionError::Provider {
                            safe_message: "Ledger folder has an unexpected direct permission."
                                .into(),
                        });
                    }
                }
                if let Some(next) = next_page_token(&json, &mut seen_tokens)? {
                    page_token = Some(next);
                    continue;
                }
                // An inherited reader looks the same whether or not
                // inheritance is disabled, so confirm the flag again after
                // the enumeration. This narrows, but cannot close, the window
                // for a concurrent change by an organizer.
                self.confirm_limited_metadata(access_token, folder_id)
                    .await?;
                return Ok(());
            }
            Err(DriveProvisionError::Provider {
                safe_message: "Google Drive permission enumeration exceeded the safety limit."
                    .into(),
            })
        })
    }

    fn grant_member_access<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        member_email: &'a str,
    ) -> ProvisionFuture<'a, String> {
        Box::pin(async move {
            let email = validated_member_email(member_email).ok_or(DriveProvisionError::Refused)?;
            let request = self
                .client
                .post(format!("{}/files/{}/permissions", self.base_url, folder_id))
                .query(&[
                    ("supportsAllDrives", "true"),
                    ("sendNotificationEmail", "false"),
                    ("fields", "id,type,role,emailAddress"),
                ])
                .json(&serde_json::json!({
                    "type": "user",
                    "role": "writer",
                    "emailAddress": email,
                    "allowFileDiscovery": false,
                }));
            let response = self
                .send(request, access_token)
                .await
                .map_err(mutation_transport_error)?;
            if response.status().as_u16() != 200 {
                return Err(mutation_status_error(response.status().as_u16()));
            }
            // From here the POST was accepted: any confirmation failure leaves
            // a grant that may exist, so it is unresolved rather than refused.
            let unresolved = || DriveProvisionError::Unresolved {
                safe_message: "Google Drive accepted the member grant but did not confirm it."
                    .into(),
            };
            let permission = read_json(response).await.map_err(|_| unresolved())?;
            if permission["type"].as_str() != Some("user")
                || permission["role"].as_str() != Some("writer")
                || !permission["emailAddress"]
                    .as_str()
                    .is_some_and(|e| e.trim().eq_ignore_ascii_case(&email))
            {
                return Err(unresolved());
            }
            permission["id"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(unresolved)
        })
    }

    fn confirm_ledger_folder<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        drive_id: &'a str,
    ) -> ProvisionFuture<'a, ()> {
        Box::pin(async move {
            let request = self
                .client
                .get(format!("{}/files/{}", self.base_url, folder_id))
                .query(&[
                    ("supportsAllDrives", "true"),
                    (
                        "fields",
                        "id,mimeType,trashed,driveId,inheritedPermissionsDisabled",
                    ),
                ]);
            let response = self.send(request, access_token).await?;
            if response.status().as_u16() != 200 {
                return Err(status_error(response.status().as_u16()));
            }
            let metadata = read_json(response).await?;
            if metadata["id"].as_str() != Some(folder_id)
                || metadata["mimeType"].as_str()
                    != Some(crate::google_resource_selection::DRIVE_FOLDER_MIME_TYPE)
                || metadata["trashed"].as_bool() != Some(false)
                || metadata["inheritedPermissionsDisabled"].as_bool() != Some(true)
                || metadata["driveId"].as_str() != Some(drive_id)
            {
                return Err(DriveProvisionError::Provider {
                    safe_message: "Google Drive did not confirm the bound limited ledger folder."
                        .into(),
                });
            }
            Ok(())
        })
    }

    fn list_direct_permissions<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
    ) -> ProvisionFuture<'a, Vec<DirectPermission>> {
        Box::pin(async move {
            let mut page_token: Option<String> = None;
            let mut seen_tokens = BTreeSet::new();
            let mut direct = Vec::new();
            for _ in 0..PERMISSION_PAGE_BUDGET {
                let mut request = self
                    .client
                    .get(format!("{}/files/{}/permissions", self.base_url, folder_id))
                    .query(&[
                        ("supportsAllDrives", "true"),
                        ("pageSize", "100"),
                        (
                            "fields",
                            "nextPageToken,permissions(id,type,role,emailAddress,permissionDetails(inherited))",
                        ),
                    ]);
                if let Some(token) = &page_token {
                    request = request.query(&[("pageToken", token.as_str())]);
                }
                let response = self.send(request, access_token).await?;
                if response.status().as_u16() != 200 {
                    return Err(status_error(response.status().as_u16()));
                }
                let json = read_json(response).await?;
                let permissions = json["permissions"].as_array().ok_or_else(|| {
                    DriveProvisionError::Provider {
                        safe_message: "Google Drive did not enumerate folder permissions.".into(),
                    }
                })?;
                for permission in permissions {
                    let malformed = || {
                        DriveProvisionError::Provider {
                        safe_message: "Google Drive returned a folder permission that could not be classified.".into(),
                    }
                    };
                    let details = permission["permissionDetails"]
                        .as_array()
                        .filter(|details| !details.is_empty())
                        .ok_or_else(malformed)?;
                    let mut inherited_flags = details.iter().map(|d| d["inherited"].as_bool());
                    if inherited_flags.clone().any(|flag| flag.is_none()) {
                        return Err(malformed());
                    }
                    if inherited_flags.all(|flag| flag == Some(true)) {
                        continue;
                    }
                    let id = permission["id"]
                        .as_str()
                        .filter(|id| !id.trim().is_empty())
                        .ok_or_else(malformed)?;
                    let kind = permission["type"]
                        .as_str()
                        .filter(|kind| DIRECT_PERMISSION_TYPES.contains(kind))
                        .ok_or_else(malformed)?;
                    let role = permission["role"]
                        .as_str()
                        .filter(|role| {
                            PRIVILEGED_DRIVE_ROLES.contains(role)
                                || NON_PRIVILEGED_DRIVE_ROLES.contains(role)
                        })
                        .ok_or_else(malformed)?;
                    if direct.iter().any(|p: &DirectPermission| p.id == id) {
                        return Err(malformed());
                    }
                    let email = permission["emailAddress"]
                        .as_str()
                        .map(|email| email.trim().to_ascii_lowercase());
                    if matches!(kind, "user" | "group") && email.is_none() {
                        return Err(malformed());
                    }
                    direct.push(DirectPermission {
                        id: id.to_string(),
                        kind: kind.to_string(),
                        role: role.to_string(),
                        email,
                    });
                }
                match next_page_token(&json, &mut seen_tokens)? {
                    Some(next) => page_token = Some(next),
                    None => return Ok(direct),
                }
            }
            Err(DriveProvisionError::Provider {
                safe_message: "Google Drive permission enumeration exceeded the safety limit."
                    .into(),
            })
        })
    }

    fn revoke_member_access<'a>(
        &'a self,
        access_token: &'a str,
        folder_id: &'a str,
        permission_id: &'a str,
    ) -> ProvisionFuture<'a, ()> {
        Box::pin(async move {
            if permission_id.trim().is_empty() {
                return Err(DriveProvisionError::Refused);
            }
            let request = self
                .client
                .delete(format!(
                    "{}/files/{}/permissions/{}",
                    self.base_url, folder_id, permission_id
                ))
                .query(&[("supportsAllDrives", "true")]);
            let response = self
                .send(request, access_token)
                .await
                .map_err(mutation_transport_error)?;
            match response.status().as_u16() {
                204 | 404 => Ok(()),
                status => Err(mutation_status_error(status)),
            }
        })
    }
}

// ── Durable routing hints ─────────────────────────────────────────

/// Per-account provisioning hints. Routing data only: a stored drive id is
/// re-checked with `drives.get` before every use, and neither field grants
/// anything.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriveStorageHint {
    /// Shared Drive this daemon last provisioned into for the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_drive_id: Option<String>,
    /// Idempotency id of a `drives.create` that has been sent but whose
    /// result is not recorded yet. Written before the call so a retry can
    /// never create a second drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_request_id: Option<String>,
    /// When the pending request id was recorded. Owner selection only binds
    /// a drive created at or after this instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_requested_at: Option<DateTime<Utc>>,
    /// Provenance: set when `shared_drive_id` was chosen by the owner
    /// through [`bind_owner_selected_shared_drive`] rather than returned by
    /// this daemon's own `drives.create`. It records that the binding is
    /// the owner's explicit selection, not proof that the drive is the one
    /// the lost request created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_selected_at: Option<DateTime<Utc>>,
    /// When a retry of the pending request returned 409 (the request id was
    /// already used, so a drive was probably created). Owner selection is
    /// offered only after this lost-create outcome has been observed, never
    /// for a request that may simply have failed before reaching Google.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_conflict_observed_at: Option<DateTime<Utc>>,
}

impl DriveStorageHint {
    /// A hint is well formed when present ids are non-blank and a drive id
    /// and a pending request are never recorded together.
    fn is_well_formed(&self) -> bool {
        let blank = |value: &Option<String>| value.as_deref().is_some_and(|v| v.trim().is_empty());
        !blank(&self.shared_drive_id)
            && !blank(&self.create_request_id)
            && !(self.shared_drive_id.is_some() && self.create_request_id.is_some())
            && (self.create_request_id.is_some() || self.create_requested_at.is_none())
            && (self.shared_drive_id.is_some() || self.owner_selected_at.is_none())
            && (self.create_request_id.is_some() || self.create_conflict_observed_at.is_none())
    }
}

/// Why the durable provisioning hints could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveHintError {
    /// The secrets store could not be read. Distinct from an absent record:
    /// treating it as "no state yet" could discard a pending request id.
    Inaccessible,
    /// A stored value exists but does not parse or is internally
    /// inconsistent. It is never silently treated as empty, because that
    /// would discard a pending request id and could create a second drive.
    Unreadable,
    /// The store rejected the write.
    WriteFailed,
    /// The write reported success but reading it back did not return the
    /// value written; durable state is unknown.
    ReadbackMismatch,
}

type DriveStorageHints = BTreeMap<String, DriveStorageHint>;

fn load_hints(
    secrets: &dyn bicameral_config::SecretsStore,
) -> Result<DriveStorageHints, DriveHintError> {
    // Only an explicitly absent record means "no setup state yet"; an
    // unreadable store fails closed. Every write is also read back.
    let Some(raw) = secrets
        .read_secret_checked(
            bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
            DRIVE_STORAGE_HINTS_KEY,
        )
        .map_err(|_| DriveHintError::Inaccessible)?
    else {
        return Ok(DriveStorageHints::new());
    };
    let hints: DriveStorageHints =
        serde_json::from_str(&raw).map_err(|_| DriveHintError::Unreadable)?;
    if hints
        .iter()
        .any(|(account, hint)| account != &account.to_ascii_lowercase() || !hint.is_well_formed())
    {
        return Err(DriveHintError::Unreadable);
    }
    Ok(hints)
}

/// Read the hint for one Google account (case-insensitive email).
pub fn load_hint(
    secrets: &dyn bicameral_config::SecretsStore,
    account: &str,
) -> Result<DriveStorageHint, DriveHintError> {
    Ok(load_hints(secrets)?
        .remove(&account.to_ascii_lowercase())
        .unwrap_or_default())
}

/// Persist the hint for one Google account and confirm it by reading it
/// back. Refuses to overwrite unreadable stored hints.
pub fn store_hint(
    secrets: &dyn bicameral_config::SecretsStore,
    account: &str,
    hint: &DriveStorageHint,
) -> Result<(), DriveHintError> {
    if !hint.is_well_formed() {
        return Err(DriveHintError::WriteFailed);
    }
    let mut hints = load_hints(secrets)?;
    hints.insert(account.to_ascii_lowercase(), hint.clone());
    let raw = serde_json::to_string(&hints).map_err(|_| DriveHintError::WriteFailed)?;
    secrets
        .write_secret(
            bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
            DRIVE_STORAGE_HINTS_KEY,
            &raw,
        )
        .map_err(|_| DriveHintError::WriteFailed)?;
    match load_hint(secrets, account) {
        Ok(read_back) if read_back == *hint => Ok(()),
        _ => Err(DriveHintError::ReadbackMismatch),
    }
}

// ── Orchestration ─────────────────────────────────────────────────

/// A typed non-ready result: wire state plus an operator-safe message.
pub type Refusal = (ProviderResourceState, String);

fn refusal(state: ProviderResourceState, message: impl Into<String>) -> Refusal {
    (state, message.into())
}

fn failed((state, message): Refusal) -> SelectionOutcome {
    SelectionOutcome::Failed { state, message }
}

/// Map a transport failure to a typed non-ready result. `refused` is the
/// step-specific message for a 403.
fn provision_error_refusal(error: &DriveProvisionError, refused: &str) -> Refusal {
    match error {
        DriveProvisionError::CredentialRejected => refusal(
            ProviderResourceState::ActionNeeded,
            "Google rejected the connection credential. Reconnect Google and retry.",
        ),
        DriveProvisionError::Refused => refusal(ProviderResourceState::ActionNeeded, refused),
        DriveProvisionError::AlreadyExists => refusal(
            ProviderResourceState::NotReady,
            "Google Drive reported a conflicting request. Try again.",
        ),
        DriveProvisionError::Provider { safe_message }
        | DriveProvisionError::Network { safe_message }
        | DriveProvisionError::Unresolved { safe_message } => {
            refusal(ProviderResourceState::NotReady, safe_message.clone())
        }
    }
}

fn hint_refusal(error: DriveHintError) -> Refusal {
    match error {
        DriveHintError::Unreadable => refusal(
            ProviderResourceState::ActionNeeded,
            "Bicameral's recorded Drive storage setup state on this device is unreadable. \
             Nothing was created. Resolve the stored setup state before retrying.",
        ),
        DriveHintError::Inaccessible => refusal(
            ProviderResourceState::NotReady,
            "Bicameral could not read its recorded Drive storage setup state on this device. \
             Nothing was created. Unlock or repair the device credential store, then retry.",
        ),
        DriveHintError::WriteFailed | DriveHintError::ReadbackMismatch => {
            refusal(ProviderResourceState::NotReady, HINT_WRITE_FAILED_MESSAGE)
        }
    }
}

const CANNOT_CREATE_DRIVES_MESSAGE: &str =
    "Bicameral needs a Google Workspace account that can create shared drives. This account \
     cannot. Ask your Workspace admin to allow shared drive creation, or connect a Workspace \
     account that has it.";

const HINT_WRITE_FAILED_MESSAGE: &str =
    "Bicameral could not record Drive storage setup state on this device. Nothing was created. \
     Try again.";

const LOST_CREATE_MESSAGE: &str =
    "An earlier request to create the Bicameral shared drive may have succeeded, but its result \
     was not received and Bicameral cannot tell which drive it created. No second drive is \
     created and none is adopted by name. To continue, choose the shared drive yourself by its \
     ID; Bicameral accepts it only if it is the single matching candidate.";

/// Validate an individual Google identity. Authority must also be checked
/// against canonical Product membership by the caller before any grant.
pub fn validated_member_email(email: &str) -> Option<String> {
    let email = email.trim();
    let (local, domain) = email.split_once('@')?;
    if local.is_empty()
        || local.chars().any(char::is_whitespace)
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(email.to_ascii_lowercase())
}

fn ledger_folder_name(now: DateTime<Utc>) -> String {
    format!("Bicameral ledger {}", now.format("%Y-%m-%d %H:%M:%S UTC"))
}

/// Resolve the Shared Drive to provision into: a daemon-recorded usable
/// drive, or a newly created drive whose request identity is durable before
/// the create call. Never adopts a drive based on its name.
async fn resolve_shared_drive(
    provisioner: &dyn DriveStorageProvisioner,
    secrets: &dyn bicameral_config::SecretsStore,
    access_token: &str,
    account_email: &str,
    now: DateTime<Utc>,
) -> Result<SharedDriveFacts, Refusal> {
    const DRIVE_REFUSED: &str =
        "Google Drive refused access to the Bicameral shared drive. Check your Workspace \
         shared drive permissions and retry.";
    let mut hint = load_hint(secrets, account_email).map_err(hint_refusal)?;

    // 1. The drive this daemon recorded, when it still exists and is usable.
    if let Some(drive_id) = hint.shared_drive_id.clone() {
        match provisioner.get_shared_drive(access_token, &drive_id).await {
            Ok(Some(drive)) if drive.usable() => return Ok(drive),
            Ok(_) => {}
            Err(error) => return Err(provision_error_refusal(&error, DRIVE_REFUSED)),
        }
    }

    // 2. Create. The request id is durable (and read back) BEFORE the call,
    // so a retry after a lost response repeats the same idempotent request.
    let reused_request = hint.create_request_id.is_some();
    let request_id = match hint.create_request_id.clone() {
        Some(request_id) => request_id,
        None => {
            let request_id = uuid::Uuid::new_v4().to_string();
            hint = DriveStorageHint {
                shared_drive_id: None,
                create_request_id: Some(request_id.clone()),
                create_requested_at: Some(now),
                owner_selected_at: None,
                create_conflict_observed_at: None,
            };
            store_hint(secrets, account_email, &hint).map_err(hint_refusal)?;
            request_id
        }
    };

    match provisioner
        .create_shared_drive(access_token, BICAMERAL_SHARED_DRIVE_NAME, &request_id)
        .await
    {
        Ok(drive) => {
            let created = DriveStorageHint {
                shared_drive_id: Some(drive.id.clone()),
                create_request_id: None,
                create_requested_at: None,
                owner_selected_at: None,
                create_conflict_observed_at: None,
            };
            // The drive exists, but setup must not proceed on an identity that
            // is not durably recorded: a later retry could not find it again.
            if store_hint(secrets, account_email, &created).is_err() {
                return Err(refusal(
                    ProviderResourceState::NotReady,
                    format!(
                        "Google created the Bicameral shared drive (ID {}), but Bicameral could \
                         not record it on this device. Nothing else was created. Recover \
                         storage setup with that shared drive ID.",
                        drive.id
                    ),
                ));
            }
            Ok(drive)
        }
        // An earlier attempt with this request id already created the drive
        // but its id was never recorded. Keep the request id and fail closed
        // for explicit owner selection; never adopt a name match.
        Err(DriveProvisionError::AlreadyExists) if reused_request => {
            // Record the lost-create outcome; it is what makes explicit owner
            // selection available. If it cannot be recorded, selection stays
            // unavailable (fail closed) and the next retry records it.
            if hint.create_conflict_observed_at.is_none() {
                let observed = DriveStorageHint {
                    create_conflict_observed_at: Some(now),
                    ..hint.clone()
                };
                if store_hint(secrets, account_email, &observed).is_err() {
                    return Err(refusal(
                        ProviderResourceState::NotReady,
                        HINT_WRITE_FAILED_MESSAGE,
                    ));
                }
            }
            Err(refusal(
                ProviderResourceState::ActionNeeded,
                LOST_CREATE_MESSAGE,
            ))
        }
        Err(DriveProvisionError::Refused) => Err(refusal(
            ProviderResourceState::ActionNeeded,
            CANNOT_CREATE_DRIVES_MESSAGE,
        )),
        Err(error) => Err(provision_error_refusal(&error, DRIVE_REFUSED)),
    }
}

/// Explicit owner selection of the Shared Drive to use after a
/// `drives.create` whose response was lost.
///
/// Google exposes no way to read back the `requestId` a drive was created
/// with, and retrying the create with the same id returns a conflict, not
/// the drive. The daemon therefore cannot prove which drive the lost request
/// created and does not claim to: a matching name, creation time and
/// organizer are not request identity. This is the owner's own authorized
/// choice, made through a paired session, and it is recorded as such
/// (`owner_selected_at`).
///
/// It is accepted only when every check passes: a create request is pending
/// for the connected account; the owner explicitly confirmed the selection;
/// the drive exists, is usable, carries the Bicameral display name and was
/// created at or after the request was recorded; it is the *only* drive
/// visible to the account that matches those conditions (any other
/// candidate, or one without a creation time, makes the choice ambiguous and
/// is refused, so an unrelated later drive cannot be silently bound); and the
/// connected owner is its only privileged member. The pending request is
/// cleared in the same verified write that records the selection, so a
/// failure leaves the request in place and never mints a new one.
pub async fn bind_owner_selected_shared_drive(
    provisioner: &dyn DriveStorageProvisioner,
    secrets: &dyn bicameral_config::SecretsStore,
    access_token: &str,
    selection: OwnerDriveSelection<'_>,
    now: DateTime<Utc>,
) -> Result<SharedDriveFacts, Refusal> {
    const NOT_BINDABLE: &str =
        "That shared drive cannot be selected for the pending Bicameral storage request.";
    if !selection.owner_confirmed {
        return Err(refusal(
            ProviderResourceState::ActionNeeded,
            "Confirm that you are choosing this shared drive yourself. Bicameral cannot prove \
             which drive the earlier request created.",
        ));
    }
    let drive_id = selection.shared_drive_id.trim();
    if drive_id.is_empty()
        || drive_id
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    {
        return Err(refusal(ProviderResourceState::NotReady, NOT_BINDABLE));
    }
    let account = provisioner.account(access_token).await.map_err(|error| {
        provision_error_refusal(
            &error,
            "Google Drive refused to describe the connected account. Reconnect Google and retry.",
        )
    })?;
    let owner_email = validated_member_email(&account.email).ok_or_else(|| {
        refusal(
            ProviderResourceState::NotReady,
            "Google Drive did not report a valid owner identity.",
        )
    })?;
    let hint = load_hint(secrets, &owner_email).map_err(hint_refusal)?;
    let (Some(_), Some(requested_at)) = (&hint.create_request_id, hint.create_requested_at) else {
        return Err(refusal(
            ProviderResourceState::NotReady,
            "No pending Bicameral shared drive request is recorded for the connected account.",
        ));
    };
    if hint.create_conflict_observed_at.is_none() {
        return Err(refusal(
            ProviderResourceState::NotReady,
            "Google has not reported that the pending shared drive request was already used. \
             Retry storage setup first; choose a drive only if Bicameral then asks you to.",
        ));
    }
    // Candidates are counted from earlier than the request instant, so a
    // daemon clock running ahead of Google's cannot hide the real drive and
    // make a later one look unique.
    let candidates_since = requested_at - chrono::Duration::minutes(SELECTION_CLOCK_SKEW_MINUTES);
    let drive = match provisioner.get_shared_drive(access_token, drive_id).await {
        Ok(Some(drive)) => drive,
        Ok(None) => return Err(refusal(ProviderResourceState::NotReady, NOT_BINDABLE)),
        Err(error) => return Err(provision_error_refusal(&error, NOT_BINDABLE)),
    };
    let is_candidate = |facts: &SharedDriveFacts| {
        facts.name == BICAMERAL_SHARED_DRIVE_NAME
            && facts
                .created_time
                .map_or(true, |created| created >= candidates_since)
    };
    if drive.id != drive_id
        || !drive.usable()
        || drive.name != BICAMERAL_SHARED_DRIVE_NAME
        || !drive
            .created_time
            .is_some_and(|created| created >= requested_at)
    {
        return Err(refusal(ProviderResourceState::NotReady, NOT_BINDABLE));
    }
    // Ambiguity refusal: every visible drive that could equally be "the" one
    // counts, usable or not. An incomplete listing is an error, not "none".
    let listed = provisioner
        .find_shared_drives_by_name(access_token, BICAMERAL_SHARED_DRIVE_NAME)
        .await
        .map_err(|error| provision_error_refusal(&error, NOT_BINDABLE))?;
    let mut candidates: Vec<&str> = listed
        .iter()
        .filter(|facts| is_candidate(facts))
        .map(|facts| facts.id.as_str())
        .collect();
    candidates.sort_unstable();
    candidates.dedup();
    if candidates != [drive_id] {
        return Err(refusal(
            ProviderResourceState::ActionNeeded,
            "More than one shared drive could be the one the earlier request created, or the \
             selected drive is not visible in the listing. Bicameral will not choose between \
             them. Remove or rename the drives you do not want, then select again.",
        ));
    }
    provisioner
        .verify_shared_drive_organizers(access_token, drive_id, &owner_email)
        .await
        .map_err(|error| {
            provision_error_refusal(
                &error,
                "Google Drive did not confirm the Product owner as sole Shared Drive organizer.",
            )
        })?;
    let bound = DriveStorageHint {
        shared_drive_id: Some(drive.id.clone()),
        create_request_id: None,
        create_requested_at: None,
        owner_selected_at: Some(now),
        create_conflict_observed_at: None,
    };
    store_hint(secrets, &owner_email, &bound).map_err(hint_refusal)?;
    Ok(drive)
}

/// Allowance for daemon/Google clock difference when counting candidate
/// drives for owner selection.
const SELECTION_CLOCK_SKEW_MINUTES: i64 = 10;

/// The owner's explicit choice of Shared Drive, as supplied through a paired
/// session. `owner_confirmed` must be true: the owner acknowledges that the
/// daemon cannot prove the drive's provenance.
#[derive(Debug, Clone, Copy)]
pub struct OwnerDriveSelection<'a> {
    pub shared_drive_id: &'a str,
    pub owner_confirmed: bool,
}

/// Daemon-validated ledger storage and the Google identity it was validated
/// for. The identity binds the readiness result to the credential that
/// produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedLedger {
    pub descriptor: ProviderResourceDescriptor,
    /// Normalized email of the Google account that owns the storage.
    pub owner_google_account: String,
}

/// Provision Product ledger storage and validate it.
///
/// Fail-closed at every step; only daemon-side validation of the folder
/// this call created, inside the drive it resolved, can produce `Ready`.
pub async fn provision_ledger_folder(
    provisioner: &dyn DriveStorageProvisioner,
    probe: &dyn DriveResourceProbe,
    secrets: &dyn bicameral_config::SecretsStore,
    access_token: &str,
    now: DateTime<Utc>,
) -> SelectionOutcome {
    match provision_ledger_storage(provisioner, probe, secrets, access_token, now).await {
        Ok(provisioned) => SelectionOutcome::Ready(provisioned.descriptor),
        Err(refusal) => failed(refusal),
    }
}

/// [`provision_ledger_folder`], also returning the owning Google identity.
pub async fn provision_ledger_storage(
    provisioner: &dyn DriveStorageProvisioner,
    probe: &dyn DriveResourceProbe,
    secrets: &dyn bicameral_config::SecretsStore,
    access_token: &str,
    now: DateTime<Utc>,
) -> Result<ProvisionedLedger, Refusal> {
    let account = provisioner.account(access_token).await.map_err(|error| {
        provision_error_refusal(
            &error,
            "Google Drive refused to describe the connected account. Reconnect Google and \
             retry.",
        )
    })?;
    // No fallback: without Shared Drive creation (admin policy, or a
    // personal account) nothing is created or shared.
    if !account.can_create_drives {
        return Err(refusal(
            ProviderResourceState::ActionNeeded,
            CANNOT_CREATE_DRIVES_MESSAGE,
        ));
    }
    let Some(owner_email) = validated_member_email(&account.email) else {
        return Err(refusal(
            ProviderResourceState::NotReady,
            "Google Drive did not report a valid owner identity.",
        ));
    };

    let drive = resolve_shared_drive(provisioner, secrets, access_token, &owner_email, now).await?;

    verify_drive_organizers(provisioner, access_token, &drive.id, &owner_email).await?;

    let folder_id = provisioner
        .create_folder(access_token, &drive.id, &ledger_folder_name(now))
        .await
        .map_err(|error| {
            provision_error_refusal(
                &error,
                "Google Drive refused to create the ledger folder in the Bicameral shared \
                 drive.",
            )
        })?;

    // The new empty folder must have limited access *before* it can hold
    // canonical events. The OAuth owner can access it as a Drive organizer;
    // no domain, group, public or nonmember permission is created here.
    provisioner
        .limit_folder_access(access_token, &folder_id)
        .await
        .map_err(|error| {
            provision_error_refusal(
                &error,
                "Google Drive refused to limit ledger-folder access to Product members.",
            )
        })?;

    let descriptor = verify_ledger_folder(
        provisioner,
        probe,
        access_token,
        &owner_email,
        &drive.id,
        &folder_id,
    )
    .await?;
    Ok(ProvisionedLedger {
        descriptor,
        owner_google_account: owner_email,
    })
}

async fn verify_drive_organizers(
    provisioner: &dyn DriveStorageProvisioner,
    access_token: &str,
    drive_id: &str,
    owner_email: &str,
) -> Result<(), Refusal> {
    // Drive organizers can always open limited folders. Do not provision
    // into, or report Ready for, a drive with unrelated organizers.
    provisioner
        .verify_shared_drive_organizers(access_token, drive_id, owner_email)
        .await
        .map_err(|error| {
            provision_error_refusal(
                &error,
                "Google Drive did not confirm the Product owner as sole Shared Drive organizer.",
            )
        })
}

/// Verify an existing ledger folder: limited access with no unexpected
/// direct grants, located in `drive_id`, writable, and with the owner still
/// the drive's only privileged member. The organizer audit runs last so a
/// change made during folder verification is still observed.
async fn verify_ledger_folder(
    provisioner: &dyn DriveStorageProvisioner,
    probe: &dyn DriveResourceProbe,
    access_token: &str,
    owner_email: &str,
    drive_id: &str,
    folder_id: &str,
) -> Result<ProviderResourceDescriptor, Refusal> {
    provisioner
        .verify_limited_folder(access_token, folder_id, owner_email)
        .await
        .map_err(|error| {
            provision_error_refusal(
                &error,
                "Google Drive could not verify limited ledger-folder access.",
            )
        })?;

    let metadata = probe
        .get_file_metadata(access_token, folder_id)
        .await
        .map_err(|error| probe_error_state(&error))?;
    if metadata.drive_id.as_deref() != Some(drive_id) {
        return Err(refusal(
            ProviderResourceState::NotReady,
            "The ledger folder is not in the Bicameral shared drive.",
        ));
    }
    let descriptor = validate_folder_metadata(folder_id, &metadata)?;
    verify_drive_organizers(provisioner, access_token, drive_id, owner_email).await?;
    Ok(descriptor)
}

/// Re-establish, immediately before the first canonical Product write, that
/// a previously `Ready` ledger folder is still usable *by the same Google
/// identity* and still member-scoped.
///
/// A cached `Ready` selection is not continuing authorization: the stored
/// credential may have been replaced by another Google account, an
/// organizer may have been added, inheritance may have been re-enabled, or
/// a direct grant may have appeared. Any of these refuses the create.
/// A change made after this check is not detected here.
pub async fn revalidate_ledger_folder(
    provisioner: &dyn DriveStorageProvisioner,
    probe: &dyn DriveResourceProbe,
    access_token: &str,
    expected_owner_google_account: &str,
    descriptor: &ProviderResourceDescriptor,
) -> Result<(), Refusal> {
    let account = provisioner.account(access_token).await.map_err(|error| {
        provision_error_refusal(
            &error,
            "Google Drive refused to describe the connected account. Reconnect Google and retry.",
        )
    })?;
    let current = validated_member_email(&account.email);
    let expected = validated_member_email(expected_owner_google_account);
    if current.is_none() || current != expected {
        return Err(refusal(
            ProviderResourceState::ActionNeeded,
            "The connected Google account changed after Drive storage was set up. Set up \
             storage again with the account that will own this Product.",
        ));
    }
    let owner_email = current.unwrap_or_default();
    let Some(drive_id) = descriptor.drive_id.as_deref().filter(|id| !id.is_empty()) else {
        return Err(refusal(
            ProviderResourceState::NotReady,
            "The ledger folder is not in the Bicameral shared drive.",
        ));
    };
    let revalidated = verify_ledger_folder(
        provisioner,
        probe,
        access_token,
        &owner_email,
        drive_id,
        &descriptor.folder_id,
    )
    .await?;
    if revalidated.folder_id != descriptor.folder_id || revalidated.drive_id != descriptor.drive_id
    {
        return Err(refusal(
            ProviderResourceState::NotReady,
            "Google Drive returned metadata for a different resource.",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::Mutex;

    /// One recorded provisioner call, in order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Call {
        Account,
        GetDrive(String),
        FindDrives(String),
        CreateDrive {
            name: String,
            request_id: String,
        },
        CreateFolder {
            drive_id: String,
            name: String,
        },
        VerifyDrive {
            drive_id: String,
            owner_email: String,
        },
        LimitFolder(String),
        VerifyFolder {
            folder_id: String,
            owner_email: String,
        },
        GrantUser {
            folder_id: String,
            email: String,
        },
        RevokeUser {
            folder_id: String,
            permission_id: String,
        },
    }

    /// Scripted provisioner double that records every call.
    pub(crate) struct ScriptedProvisioner {
        pub(crate) account: Result<DriveAccount, DriveProvisionError>,
        /// Drives visible to `drives.get`.
        pub(crate) drives: Mutex<Vec<SharedDriveFacts>>,
        /// Result of `drives.list` by name.
        pub(crate) listed: Mutex<Vec<SharedDriveFacts>>,
        /// Queued `drives.create` results; when empty a drive
        /// `created-drive-N` is produced.
        pub(crate) create_results: Mutex<Vec<Result<SharedDriveFacts, DriveProvisionError>>>,
        pub(crate) folder: Result<String, DriveProvisionError>,
        pub(crate) drive_acl: Result<(), DriveProvisionError>,
        /// Queued organizer-audit results consumed before `drive_acl`, to
        /// model organizer drift between two audits of one run.
        pub(crate) drive_acl_sequence: Mutex<Vec<Result<(), DriveProvisionError>>>,
        pub(crate) limit: Result<(), DriveProvisionError>,
        pub(crate) verify: Result<(), DriveProvisionError>,
        pub(crate) grant: Result<String, DriveProvisionError>,
        pub(crate) revoke: Result<(), DriveProvisionError>,
        pub(crate) calls: Mutex<Vec<Call>>,
        /// Delay inside `drives.list` and `drives.create`, so overlapping
        /// runs interleave unless something serializes them.
        pub(crate) pause: std::time::Duration,
        /// Panic inside the `about` call, to prove a crashed run is recorded.
        pub(crate) panic_on_account: bool,
    }

    pub(crate) fn drive(id: &str) -> SharedDriveFacts {
        SharedDriveFacts {
            id: id.into(),
            name: BICAMERAL_SHARED_DRIVE_NAME.into(),
            can_add_children: true,
            can_share: true,
            created_time: Some(chrono::Utc::now()),
        }
    }

    impl ScriptedProvisioner {
        pub(crate) fn workspace() -> Self {
            Self {
                account: Ok(DriveAccount {
                    email: "Owner@Example.com".into(),
                    can_create_drives: true,
                }),
                drives: Mutex::new(Vec::new()),
                listed: Mutex::new(Vec::new()),
                create_results: Mutex::new(Vec::new()),
                folder: Ok("ledger-folder-1".into()),
                drive_acl: Ok(()),
                drive_acl_sequence: Mutex::new(Vec::new()),
                limit: Ok(()),
                verify: Ok(()),
                grant: Ok("member-permission".into()),
                revoke: Ok(()),
                calls: Mutex::new(Vec::new()),
                pause: std::time::Duration::ZERO,
                panic_on_account: false,
            }
        }

        pub(crate) fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, call: Call) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl DriveStorageProvisioner for ScriptedProvisioner {
        fn account<'a>(&'a self, _access_token: &'a str) -> ProvisionFuture<'a, DriveAccount> {
            self.record(Call::Account);
            let result = self.account.clone();
            let panic_on_account = self.panic_on_account;
            Box::pin(async move {
                assert!(!panic_on_account, "scripted provisioner panic");
                result
            })
        }

        fn get_shared_drive<'a>(
            &'a self,
            _access_token: &'a str,
            drive_id: &'a str,
        ) -> ProvisionFuture<'a, Option<SharedDriveFacts>> {
            self.record(Call::GetDrive(drive_id.into()));
            let found = self
                .drives
                .lock()
                .unwrap()
                .iter()
                .find(|drive| drive.id == drive_id)
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn find_shared_drives_by_name<'a>(
            &'a self,
            _access_token: &'a str,
            name: &'a str,
        ) -> ProvisionFuture<'a, Vec<SharedDriveFacts>> {
            self.record(Call::FindDrives(name.into()));
            let listed = self.listed.lock().unwrap().clone();
            let pause = self.pause;
            Box::pin(async move {
                if !pause.is_zero() {
                    tokio::time::sleep(pause).await;
                }
                Ok(listed)
            })
        }

        fn create_shared_drive<'a>(
            &'a self,
            _access_token: &'a str,
            name: &'a str,
            request_id: &'a str,
        ) -> ProvisionFuture<'a, SharedDriveFacts> {
            self.record(Call::CreateDrive {
                name: name.into(),
                request_id: request_id.into(),
            });
            let mut queued = self.create_results.lock().unwrap();
            let result = if queued.is_empty() {
                let created = self
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| matches!(call, Call::CreateDrive { .. }))
                    .count();
                Ok(drive(&format!("created-drive-{created}")))
            } else {
                queued.remove(0)
            };
            if let Ok(created) = &result {
                self.drives.lock().unwrap().push(created.clone());
            }
            drop(queued);
            let pause = self.pause;
            Box::pin(async move {
                if !pause.is_zero() {
                    tokio::time::sleep(pause).await;
                }
                result
            })
        }

        fn create_folder<'a>(
            &'a self,
            _access_token: &'a str,
            drive_id: &'a str,
            name: &'a str,
        ) -> ProvisionFuture<'a, String> {
            self.record(Call::CreateFolder {
                drive_id: drive_id.into(),
                name: name.into(),
            });
            let result = self.folder.clone();
            Box::pin(async move { result })
        }

        fn verify_shared_drive_organizers<'a>(
            &'a self,
            _access_token: &'a str,
            drive_id: &'a str,
            owner_email: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            self.record(Call::VerifyDrive {
                drive_id: drive_id.into(),
                owner_email: owner_email.into(),
            });
            let mut queued = self.drive_acl_sequence.lock().unwrap();
            let result = if queued.is_empty() {
                self.drive_acl.clone()
            } else {
                queued.remove(0)
            };
            drop(queued);
            Box::pin(async move { result })
        }

        fn limit_folder_access<'a>(
            &'a self,
            _access_token: &'a str,
            folder_id: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            self.record(Call::LimitFolder(folder_id.into()));
            let result = self.limit.clone();
            Box::pin(async move { result })
        }

        fn verify_limited_folder<'a>(
            &'a self,
            _access_token: &'a str,
            folder_id: &'a str,
            owner_email: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            self.record(Call::VerifyFolder {
                folder_id: folder_id.into(),
                owner_email: owner_email.into(),
            });
            let result = self.verify.clone();
            Box::pin(async move { result })
        }

        fn grant_member_access<'a>(
            &'a self,
            _access_token: &'a str,
            folder_id: &'a str,
            member_email: &'a str,
        ) -> ProvisionFuture<'a, String> {
            self.record(Call::GrantUser {
                folder_id: folder_id.into(),
                email: member_email.into(),
            });
            let result = self.grant.clone();
            Box::pin(async move { result })
        }

        fn confirm_ledger_folder<'a>(
            &'a self,
            _access_token: &'a str,
            _folder_id: &'a str,
            _drive_id: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
        fn list_direct_permissions<'a>(
            &'a self,
            _access_token: &'a str,
            _folder_id: &'a str,
        ) -> ProvisionFuture<'a, Vec<DirectPermission>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn revoke_member_access<'a>(
            &'a self,
            _access_token: &'a str,
            folder_id: &'a str,
            permission_id: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            self.record(Call::RevokeUser {
                folder_id: folder_id.into(),
                permission_id: permission_id.into(),
            });
            let result = self.revoke.clone();
            Box::pin(async move { result })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{drive, Call, ScriptedProvisioner};
    use super::*;
    use crate::google_resource_selection::{
        DriveFileMetadata, DriveProbeFuture, DRIVE_FOLDER_MIME_TYPE,
    };
    use bicameral_config::{InMemorySecretsStore, SecretsStore};
    use std::sync::Mutex;

    const ACCOUNT: &str = "Owner@Example.com";

    /// Probe double reporting the folder inside `drive_id`.
    struct FolderProbe {
        drive_id: Option<String>,
        can_add_children: bool,
    }

    impl FolderProbe {
        fn in_drive(drive_id: &str) -> Self {
            Self {
                drive_id: Some(drive_id.into()),
                can_add_children: true,
            }
        }
    }

    impl DriveResourceProbe for FolderProbe {
        fn get_file_metadata<'a>(
            &'a self,
            _access_token: &'a str,
            file_id: &'a str,
        ) -> DriveProbeFuture<'a> {
            let metadata = DriveFileMetadata {
                id: file_id.into(),
                name: "Bicameral ledger".into(),
                mime_type: DRIVE_FOLDER_MIME_TYPE.into(),
                trashed: false,
                drive_id: self.drive_id.clone(),
                can_add_children: self.can_add_children,
                can_list_children: Some(true),
            };
            Box::pin(async move { Ok(metadata) })
        }
    }

    async fn run(
        provisioner: &ScriptedProvisioner,
        probe: &FolderProbe,
        secrets: &dyn SecretsStore,
    ) -> SelectionOutcome {
        provision_ledger_folder(provisioner, probe, secrets, "token", chrono::Utc::now()).await
    }

    fn limit_calls(provisioner: &ScriptedProvisioner) -> Vec<Call> {
        provisioner
            .calls()
            .into_iter()
            .filter(|call| matches!(call, Call::LimitFolder(_)))
            .collect()
    }

    fn create_drive_calls(provisioner: &ScriptedProvisioner) -> Vec<String> {
        provisioner
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::CreateDrive { request_id, .. } => Some(request_id),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn fresh_account_creates_drive_and_limited_folder_without_domain_share() {
        let provisioner = ScriptedProvisioner::workspace();
        let secrets = InMemorySecretsStore::new();
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;

        let SelectionOutcome::Ready(descriptor) = outcome else {
            panic!("expected Ready, got {outcome:?}");
        };
        assert_eq!(descriptor.folder_id, "ledger-folder-1");
        assert_eq!(descriptor.drive_id.as_deref(), Some("created-drive-1"));

        let calls = provisioner.calls();
        assert!(matches!(calls[0], Call::Account));
        assert!(calls.iter().any(|call| matches!(
            call,
            Call::CreateFolder { drive_id, name }
                if drive_id == "created-drive-1" && name.starts_with("Bicameral ledger ")
        )));
        // Folder inheritance is disabled and verified; no domain grant.
        assert_eq!(
            limit_calls(&provisioner),
            vec![Call::LimitFolder("ledger-folder-1".into())]
        );
        assert!(calls.contains(&Call::VerifyDrive {
            drive_id: "created-drive-1".into(),
            owner_email: "owner@example.com".into()
        }));
        assert!(calls.contains(&Call::VerifyFolder {
            folder_id: "ledger-folder-1".into(),
            owner_email: "owner@example.com".into()
        }));
        assert!(!calls.iter().any(|c| matches!(c, Call::GrantUser { .. })));

        // The drive id is recorded and the pending request id is cleared.
        let hint = load_hint(&secrets, ACCOUNT).unwrap();
        assert_eq!(hint.shared_drive_id.as_deref(), Some("created-drive-1"));
        assert_eq!(hint.create_request_id, None);
    }

    #[tokio::test]
    async fn account_that_cannot_create_drives_is_refused_and_nothing_is_created() {
        let mut provisioner = ScriptedProvisioner::workspace();
        provisioner.account = Ok(DriveAccount {
            email: "owner@personal.example".into(),
            can_create_drives: false,
        });
        let secrets = InMemorySecretsStore::new();
        let outcome = run(&provisioner, &FolderProbe::in_drive("x"), &secrets).await;

        assert_eq!(
            outcome,
            SelectionOutcome::Failed {
                state: ProviderResourceState::ActionNeeded,
                message: CANNOT_CREATE_DRIVES_MESSAGE.into(),
            }
        );
        assert_eq!(provisioner.calls(), vec![Call::Account]);
        assert_eq!(
            load_hint(&secrets, "owner@personal.example").unwrap(),
            Default::default()
        );
    }

    #[tokio::test]
    async fn stored_drive_id_is_reused_without_listing_or_creating() {
        let provisioner = ScriptedProvisioner::workspace();
        provisioner
            .drives
            .lock()
            .unwrap()
            .push(drive("stored-drive"));
        let secrets = InMemorySecretsStore::new();
        store_hint(
            &secrets,
            ACCOUNT,
            &DriveStorageHint {
                shared_drive_id: Some("stored-drive".into()),
                create_request_id: None,
                create_requested_at: None,
                owner_selected_at: None,
                create_conflict_observed_at: None,
            },
        )
        .unwrap();

        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("stored-drive"),
            &secrets,
        )
        .await;
        assert!(matches!(outcome, SelectionOutcome::Ready(_)));
        let calls = provisioner.calls();
        assert!(calls.contains(&Call::GetDrive("stored-drive".into())));
        assert!(!calls.iter().any(|call| matches!(call, Call::FindDrives(_))));
        assert!(create_drive_calls(&provisioner).is_empty());
    }

    #[tokio::test]
    async fn vanished_stored_drive_falls_through_to_a_new_drive() {
        let provisioner = ScriptedProvisioner::workspace();
        let secrets = InMemorySecretsStore::new();
        store_hint(
            &secrets,
            ACCOUNT,
            &DriveStorageHint {
                shared_drive_id: Some("deleted-drive".into()),
                create_request_id: None,
                create_requested_at: None,
                owner_selected_at: None,
                create_conflict_observed_at: None,
            },
        )
        .unwrap();

        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        assert!(matches!(outcome, SelectionOutcome::Ready(_)));
        assert_eq!(create_drive_calls(&provisioner).len(), 1);
        assert_eq!(
            load_hint(&secrets, ACCOUNT)
                .unwrap()
                .shared_drive_id
                .as_deref(),
            Some("created-drive-1")
        );
    }

    #[tokio::test]
    async fn request_id_is_persisted_before_create_and_reused_on_retry() {
        // First attempt: create fails at the transport after the request id
        // was recorded.
        let provisioner = ScriptedProvisioner::workspace();
        provisioner
            .create_results
            .lock()
            .unwrap()
            .push(Err(DriveProvisionError::Network {
                safe_message: "Could not reach Google Drive.".into(),
            }));
        let secrets = InMemorySecretsStore::new();
        let first = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-2"),
            &secrets,
        )
        .await;
        assert!(matches!(first, SelectionOutcome::Failed { .. }));
        let pending = load_hint(&secrets, ACCOUNT)
            .unwrap()
            .create_request_id
            .expect("request id is durable before the create call");
        assert_eq!(create_drive_calls(&provisioner), vec![pending.clone()]);
        assert!(limit_calls(&provisioner).is_empty());

        // Retry: the same request id is sent again.
        let second = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-2"),
            &secrets,
        )
        .await;
        assert!(matches!(second, SelectionOutcome::Ready(_)));
        assert_eq!(
            create_drive_calls(&provisioner),
            vec![pending.clone(), pending]
        );
        assert_eq!(
            load_hint(&secrets, ACCOUNT).unwrap().create_request_id,
            None
        );
    }

    #[tokio::test]
    async fn conflict_on_a_reused_request_id_fails_closed_for_owner_recovery_without_duplicating() {
        let provisioner = ScriptedProvisioner::workspace();
        provisioner
            .create_results
            .lock()
            .unwrap()
            .push(Err(DriveProvisionError::AlreadyExists));
        let secrets = InMemorySecretsStore::new();
        store_hint(
            &secrets,
            ACCOUNT,
            &DriveStorageHint {
                shared_drive_id: None,
                create_request_id: Some("req-earlier".into()),
                create_requested_at: Some(chrono::Utc::now()),
                owner_selected_at: None,
                create_conflict_observed_at: None,
            },
        )
        .unwrap();

        let outcome = run(&provisioner, &FolderProbe::in_drive("x"), &secrets).await;
        assert!(matches!(
            outcome,
            SelectionOutcome::Failed {
                state: ProviderResourceState::ActionNeeded,
                ..
            }
        ));
        // One create attempt, with the earlier id, and the id is kept.
        assert_eq!(create_drive_calls(&provisioner), vec!["req-earlier"]);
        assert_eq!(
            load_hint(&secrets, ACCOUNT)
                .unwrap()
                .create_request_id
                .as_deref(),
            Some("req-earlier")
        );
        assert!(
            load_hint(&secrets, ACCOUNT)
                .unwrap()
                .create_conflict_observed_at
                .is_some(),
            "the lost-create outcome is recorded; it enables owner selection"
        );
        assert!(limit_calls(&provisioner).is_empty());
    }

    #[tokio::test]
    async fn name_only_match_is_not_adopted() {
        let provisioner = ScriptedProvisioner::workspace();
        *provisioner.listed.lock().unwrap() = vec![drive("existing-drive")];
        let secrets = InMemorySecretsStore::new();

        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        assert!(matches!(outcome, SelectionOutcome::Ready(_)));
        assert_eq!(create_drive_calls(&provisioner).len(), 1);
        assert!(!provisioner
            .calls()
            .iter()
            .any(|c| matches!(c, Call::FindDrives(_))));
        assert_eq!(
            load_hint(&secrets, ACCOUNT)
                .unwrap()
                .shared_drive_id
                .as_deref(),
            Some("created-drive-1")
        );
    }

    #[tokio::test]
    async fn ambiguous_or_unusable_name_matches_create_a_new_drive() {
        // Two drives with the same name.
        let provisioner = ScriptedProvisioner::workspace();
        *provisioner.listed.lock().unwrap() = vec![drive("drive-a"), drive("drive-b")];
        let secrets = InMemorySecretsStore::new();
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        assert!(matches!(outcome, SelectionOutcome::Ready(_)));
        assert_eq!(create_drive_calls(&provisioner).len(), 1);

        // One match the caller cannot share in.
        let provisioner = ScriptedProvisioner::workspace();
        let mut read_only = drive("someone-elses-drive");
        read_only.can_share = false;
        *provisioner.listed.lock().unwrap() = vec![read_only];
        let secrets = InMemorySecretsStore::new();
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        assert!(matches!(outcome, SelectionOutcome::Ready(_)));
        assert_eq!(create_drive_calls(&provisioner).len(), 1);
    }

    #[tokio::test]
    async fn refused_limited_access_is_not_ready() {
        let mut provisioner = ScriptedProvisioner::workspace();
        provisioner.limit = Err(DriveProvisionError::Refused);
        let secrets = InMemorySecretsStore::new();
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        let SelectionOutcome::Failed { state, message } = outcome else {
            panic!("a refused limited-access change must not be Ready");
        };
        assert_eq!(state, ProviderResourceState::ActionNeeded);
        assert!(message.contains("limit"));
    }

    #[tokio::test]
    async fn folder_outside_the_provisioned_drive_is_not_ready() {
        for probe in [
            FolderProbe::in_drive("some-other-drive"),
            FolderProbe {
                drive_id: None,
                can_add_children: true,
            },
        ] {
            let provisioner = ScriptedProvisioner::workspace();
            let secrets = InMemorySecretsStore::new();
            let outcome = run(&provisioner, &probe, &secrets).await;
            assert!(matches!(
                outcome,
                SelectionOutcome::Failed {
                    state: ProviderResourceState::NotReady,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn unwritable_folder_fails_validation() {
        let provisioner = ScriptedProvisioner::workspace();
        let secrets = InMemorySecretsStore::new();
        let probe = FolderProbe {
            drive_id: Some("created-drive-1".into()),
            can_add_children: false,
        };
        let outcome = run(&provisioner, &probe, &secrets).await;
        assert!(matches!(
            outcome,
            SelectionOutcome::Failed {
                state: ProviderResourceState::ActionNeeded,
                ..
            }
        ));
    }

    /// Store whose writes fail: the request id cannot be made durable.
    struct ReadOnlyStore;
    impl SecretsStore for ReadOnlyStore {
        fn read_secret_checked(
            &self,
            _s: &str,
            _k: &str,
        ) -> Result<Option<String>, bicameral_config::SecretReadError> {
            Ok(None)
        }
        fn write_secret(&self, _s: &str, _k: &str, _v: &str) -> anyhow::Result<()> {
            anyhow::bail!("write refused")
        }
        fn delete_secret(&self, _s: &str, _k: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn create_is_not_sent_when_the_request_id_cannot_be_recorded() {
        let provisioner = ScriptedProvisioner::workspace();
        let outcome = run(&provisioner, &FolderProbe::in_drive("x"), &ReadOnlyStore).await;
        assert!(matches!(outcome, SelectionOutcome::Failed { .. }));
        assert!(create_drive_calls(&provisioner).is_empty());
    }

    #[test]
    fn member_email_requires_a_specific_google_identity() {
        assert_eq!(
            validated_member_email("Owner@Example.com").as_deref(),
            Some("owner@example.com")
        );
        assert_eq!(validated_member_email("no-at-sign"), None);
        assert_eq!(validated_member_email("trailing@"), None);
        assert_eq!(validated_member_email("user@localhost"), None);
        assert_eq!(validated_member_email("any one@example.com"), None);
    }

    #[test]
    fn hints_are_per_account_and_carry_no_token_material() {
        let secrets = InMemorySecretsStore::new();
        store_hint(
            &secrets,
            "A@Example.com",
            &DriveStorageHint {
                shared_drive_id: Some("drive-a".into()),
                create_request_id: None,
                create_requested_at: None,
                owner_selected_at: None,
                create_conflict_observed_at: None,
            },
        )
        .unwrap();
        assert_eq!(
            load_hint(&secrets, "a@example.com")
                .unwrap()
                .shared_drive_id
                .as_deref(),
            Some("drive-a")
        );
        assert_eq!(
            load_hint(&secrets, "b@example.com").unwrap(),
            Default::default()
        );
        let raw = secrets
            .read_secret(
                bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
                DRIVE_STORAGE_HINTS_KEY,
            )
            .unwrap();
        assert!(!raw.contains("token"));
    }

    // ── Live transport contract (local stub, no network) ──────────

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        path: String,
        query: String,
        authorization: String,
        body: String,
    }

    async fn spawn_drive_stub(
        responses: Vec<(u16, serde_json::Value)>,
    ) -> (String, std::sync::Arc<Mutex<Vec<Recorded>>>) {
        use axum::extract::Request;
        let recorded = std::sync::Arc::new(Mutex::new(Vec::<Recorded>::new()));
        let queue = std::sync::Arc::new(Mutex::new(responses));
        let sink = recorded.clone();
        let app = axum::Router::new().fallback(move |request: Request| {
            let sink = sink.clone();
            let queue = queue.clone();
            async move {
                let (parts, body) = request.into_parts();
                let bytes = axum::body::to_bytes(body, 65536).await.unwrap();
                sink.lock().unwrap().push(Recorded {
                    method: parts.method.to_string(),
                    path: parts.uri.path().to_string(),
                    query: parts.uri.query().unwrap_or_default().to_string(),
                    authorization: parts
                        .headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string(),
                    body: String::from_utf8(bytes.to_vec()).unwrap(),
                });
                let (status, json) = queue.lock().unwrap().remove(0);
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [("content-type", "application/json")],
                    json.to_string(),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/drive/v3"), recorded)
    }

    fn query_pairs(query: &str) -> BTreeMap<String, String> {
        reqwest::Url::parse(&format!("http://stub.invalid/?{query}"))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[tokio::test]
    async fn live_transport_never_grants_domain_and_checks_folder_limitation() {
        let (base, recorded) = spawn_drive_stub(vec![
            (
                200,
                serde_json::json!({"inheritedPermissionsDisabled": true}),
            ),
            (
                200,
                serde_json::json!({
                    "id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE,
                    "inheritedPermissionsDisabled": true,
                    "capabilities": {"canListChildren": true}
                }),
            ),
            (200, serde_json::json!({"permissions": []})),
            (
                200,
                serde_json::json!({
                    "id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE,
                    "inheritedPermissionsDisabled": true,
                    "capabilities": {"canListChildren": true}
                }),
            ),
            (
                200,
                serde_json::json!({
                    "id": "permission-1", "type": "user", "role": "writer",
                    "emailAddress": "member@example.com"
                }),
            ),
            (204, serde_json::json!({})),
            (403, serde_json::json!({})),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.limit_folder_access("token", "folder-1").await.unwrap();
        live.verify_limited_folder("token", "folder-1", "owner@example.com")
            .await
            .unwrap();
        let id = live
            .grant_member_access("token", "folder-1", "member@example.com")
            .await
            .unwrap();
        assert_eq!(id, "permission-1");
        live.revoke_member_access("token", "folder-1", &id)
            .await
            .unwrap();
        assert_eq!(
            live.limit_folder_access("token", "other-folder").await,
            Err(DriveProvisionError::Refused)
        );

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 7);
        assert!(calls.iter().all(|c| c.authorization == "Bearer token"));
        assert_eq!(
            (calls[0].method.as_str(), calls[0].path.as_str()),
            ("PATCH", "/drive/v3/files/folder-1")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&calls[0].body).unwrap(),
            serde_json::json!({"inheritedPermissionsDisabled": true})
        );
        assert_eq!(
            (calls[1].method.as_str(), calls[1].path.as_str()),
            ("GET", "/drive/v3/files/folder-1")
        );
        assert_eq!(query_pairs(&calls[1].query)["supportsAllDrives"], "true");
        assert_eq!(
            (calls[2].method.as_str(), calls[2].path.as_str()),
            ("GET", "/drive/v3/files/folder-1/permissions")
        );
        // The limited-access flag is confirmed again after enumeration.
        assert_eq!(
            (calls[3].method.as_str(), calls[3].path.as_str()),
            ("GET", "/drive/v3/files/folder-1")
        );
        assert_eq!(
            (calls[4].method.as_str(), calls[4].path.as_str()),
            ("POST", "/drive/v3/files/folder-1/permissions")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&calls[4].body).unwrap(),
            serde_json::json!({
                "type": "user", "role": "writer", "emailAddress": "member@example.com",
                "allowFileDiscovery": false
            })
        );
        assert_eq!(
            (calls[5].method.as_str(), calls[5].path.as_str()),
            (
                "DELETE",
                "/drive/v3/files/folder-1/permissions/permission-1"
            )
        );
        assert!(!calls.iter().any(|c| c.body.contains("\"type\":\"domain\"")));
    }

    #[tokio::test]
    async fn limited_folder_must_verify_before_ready() {
        let mut provisioner = ScriptedProvisioner::workspace();
        provisioner.verify = Err(DriveProvisionError::Provider {
            safe_message: "Google Drive did not confirm limited ledger-folder access.".into(),
        });
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &InMemorySecretsStore::new(),
        )
        .await;
        assert!(matches!(
            outcome,
            SelectionOutcome::Failed {
                state: ProviderResourceState::NotReady,
                ..
            }
        ));
        assert_eq!(
            limit_calls(&provisioner),
            vec![Call::LimitFolder("ledger-folder-1".into())]
        );
    }

    #[tokio::test]
    async fn an_unexpected_direct_domain_grant_prevents_folder_readiness() {
        let (base, _) = spawn_drive_stub(vec![
            (
                200,
                serde_json::json!({
                    "id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE,
                    "inheritedPermissionsDisabled": true,
                    "capabilities": {"canListChildren": true}
                }),
            ),
            (
                200,
                serde_json::json!({"permissions": [{
                    "type": "domain", "role": "writer",
                    "permissionDetails": [{"inherited": false}]
                }]}),
            ),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        assert!(live
            .verify_limited_folder("token", "folder-1", "owner@example.com")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn inherited_domain_metadata_only_is_not_a_direct_ledger_grant() {
        let (base, _) = spawn_drive_stub(vec![
            (
                200,
                serde_json::json!({
                    "id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE,
                    "inheritedPermissionsDisabled": true,
                    "capabilities": {"canListChildren": true}
                }),
            ),
            (
                200,
                serde_json::json!({"permissions": [{
                    "type": "domain", "role": "reader", "view": "metadata",
                    "permissionDetails": [{"inherited": true}]
                }]}),
            ),
            (
                200,
                serde_json::json!({
                    "id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE,
                    "inheritedPermissionsDisabled": true,
                    "capabilities": {"canListChildren": true}
                }),
            ),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.verify_limited_folder("token", "folder-1", "owner@example.com")
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn shared_drive_with_unrelated_organizer_fails_before_folder_creation() {
        let mut provisioner = ScriptedProvisioner::workspace();
        provisioner.drive_acl = Err(DriveProvisionError::Provider {
            safe_message: "Shared Drive contains an organizer outside the Product owner identity."
                .into(),
        });
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &InMemorySecretsStore::new(),
        )
        .await;
        assert!(matches!(
            outcome,
            SelectionOutcome::Failed {
                state: ProviderResourceState::NotReady,
                ..
            }
        ));
        assert!(!provisioner
            .calls()
            .iter()
            .any(|call| matches!(call, Call::CreateFolder { .. })));
    }

    #[tokio::test]
    async fn live_drive_organizer_audit_rejects_another_manager() {
        let (base, _) = spawn_drive_stub(vec![(
            200,
            serde_json::json!({"permissions": [
                {"type": "user", "emailAddress": "owner@example.com", "role": "organizer"},
                {"type": "user", "emailAddress": "other@example.com", "role": "organizer"}
            ]}),
        )])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        assert!(live
            .verify_shared_drive_organizers("token", "drive-1", "owner@example.com")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn live_drive_organizer_audit_accepts_owner_only() {
        let (base, _) = spawn_drive_stub(vec![(
            200,
            serde_json::json!({"permissions": [
                {"type": "user", "emailAddress": "owner@example.com", "role": "organizer"}
            ]}),
        )])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.verify_shared_drive_organizers("token", "drive-1", "owner@example.com")
            .await
            .unwrap();
    }

    // ── Persistence failure, ambiguity and recovery (#111 remediation) ──

    /// Store that can fail the Nth write, drop a write silently, or hold a
    /// preloaded raw value.
    struct FaultyStore {
        inner: InMemorySecretsStore,
        writes: std::sync::atomic::AtomicUsize,
        fail_write: Option<usize>,
        drop_write: Option<usize>,
    }

    impl FaultyStore {
        fn failing_write(index: usize) -> Self {
            Self {
                inner: InMemorySecretsStore::new(),
                writes: Default::default(),
                fail_write: Some(index),
                drop_write: None,
            }
        }
        fn dropping_write(index: usize) -> Self {
            Self {
                inner: InMemorySecretsStore::new(),
                writes: Default::default(),
                fail_write: None,
                drop_write: Some(index),
            }
        }
    }

    impl SecretsStore for FaultyStore {
        fn read_secret_checked(
            &self,
            source_id: &str,
            key: &str,
        ) -> Result<Option<String>, bicameral_config::SecretReadError> {
            self.inner.read_secret_checked(source_id, key)
        }
        fn write_secret(&self, source_id: &str, key: &str, value: &str) -> anyhow::Result<()> {
            let index = self
                .writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if Some(index) == self.fail_write {
                anyhow::bail!("injected write failure");
            }
            if Some(index) == self.drop_write {
                return Ok(());
            }
            self.inner.write_secret(source_id, key, value)
        }
        fn delete_secret(&self, source_id: &str, key: &str) -> anyhow::Result<()> {
            self.inner.delete_secret(source_id, key)
        }
    }

    fn raw_hints(secrets: &dyn SecretsStore) -> Option<String> {
        secrets.read_secret(
            bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
            DRIVE_STORAGE_HINTS_KEY,
        )
    }

    fn write_raw_hints(secrets: &dyn SecretsStore, raw: &str) {
        secrets
            .write_secret(
                bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
                DRIVE_STORAGE_HINTS_KEY,
                raw,
            )
            .unwrap();
    }

    fn folder_calls(provisioner: &ScriptedProvisioner) -> usize {
        provisioner
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::CreateFolder { .. }))
            .count()
    }

    #[tokio::test]
    async fn failed_drive_identity_write_blocks_folder_creation_and_reuses_request() {
        // Write 0 records the request id; write 1 (the created drive id) fails.
        let secrets = FaultyStore::failing_write(1);
        let provisioner = ScriptedProvisioner::workspace();
        let first = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        let SelectionOutcome::Failed { state, message } = first else {
            panic!("expected Failed, got {first:?}");
        };
        assert_eq!(state, ProviderResourceState::NotReady);
        // The operator learns the created drive id for owner recovery.
        assert!(message.contains("created-drive-1"), "{message}");
        let pending = load_hint(&secrets, ACCOUNT).unwrap();
        assert!(pending.shared_drive_id.is_none());
        let request = pending
            .create_request_id
            .expect("original request retained");
        assert_eq!(create_drive_calls(&provisioner), vec![request.clone()]);
        assert_eq!(folder_calls(&provisioner), 0);
        assert!(limit_calls(&provisioner).is_empty());

        // Retry repeats the same request; Google answers 409 and setup fails
        // closed instead of minting a new request or adopting by name.
        provisioner
            .create_results
            .lock()
            .unwrap()
            .push(Err(DriveProvisionError::AlreadyExists));
        let retry = run(&provisioner, &FolderProbe::in_drive("x"), &secrets).await;
        assert!(matches!(
            retry,
            SelectionOutcome::Failed {
                state: ProviderResourceState::ActionNeeded,
                ..
            }
        ));
        assert_eq!(
            create_drive_calls(&provisioner),
            vec![request.clone(), request]
        );
        assert!(!provisioner
            .calls()
            .iter()
            .any(|call| matches!(call, Call::FindDrives(_) | Call::CreateFolder { .. })));
    }

    #[tokio::test]
    async fn silently_dropped_request_id_write_sends_no_create() {
        let secrets = FaultyStore::dropping_write(0);
        let provisioner = ScriptedProvisioner::workspace();
        let outcome = run(&provisioner, &FolderProbe::in_drive("x"), &secrets).await;
        assert!(matches!(
            outcome,
            SelectionOutcome::Failed {
                state: ProviderResourceState::NotReady,
                ..
            }
        ));
        assert!(create_drive_calls(&provisioner).is_empty());
        assert_eq!(folder_calls(&provisioner), 0);
    }

    #[tokio::test]
    async fn silently_dropped_drive_id_write_is_not_ready() {
        let secrets = FaultyStore::dropping_write(1);
        let provisioner = ScriptedProvisioner::workspace();
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &secrets,
        )
        .await;
        assert!(matches!(outcome, SelectionOutcome::Failed { .. }));
        assert_eq!(folder_calls(&provisioner), 0);
        assert!(load_hint(&secrets, ACCOUNT)
            .unwrap()
            .create_request_id
            .is_some());
    }

    /// Store whose checked reads fail for selected read indexes, modelling
    /// a locked or erroring OS keyring (distinct from an absent record).
    struct FlakyReadStore {
        inner: InMemorySecretsStore,
        reads: std::sync::atomic::AtomicUsize,
        fail_reads: Vec<usize>,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl FlakyReadStore {
        fn failing(fail_reads: Vec<usize>) -> Self {
            Self {
                inner: InMemorySecretsStore::new(),
                reads: Default::default(),
                fail_reads,
                writes: Default::default(),
            }
        }
    }

    impl SecretsStore for FlakyReadStore {
        fn read_secret_checked(
            &self,
            source_id: &str,
            key: &str,
        ) -> Result<Option<String>, bicameral_config::SecretReadError> {
            let index = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_reads.contains(&index) {
                return Err(bicameral_config::SecretReadError {
                    message: "injected keyring read failure".into(),
                });
            }
            self.inner.read_secret_checked(source_id, key)
        }
        fn write_secret(&self, source_id: &str, key: &str, value: &str) -> anyhow::Result<()> {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.write_secret(source_id, key, value)
        }
        fn delete_secret(&self, source_id: &str, key: &str) -> anyhow::Result<()> {
            self.inner.delete_secret(source_id, key)
        }
    }

    #[tokio::test]
    async fn inaccessible_hint_store_is_not_mistaken_for_absent_state() {
        // Absent record: a fresh account proceeds to create.
        let absent = InMemorySecretsStore::new();
        let provisioner = ScriptedProvisioner::workspace();
        run(&provisioner, &FolderProbe::in_drive("x"), &absent).await;
        assert_eq!(create_drive_calls(&provisioner).len(), 1);

        // Inaccessible store: nothing is created and nothing is written.
        let store = FlakyReadStore::failing(vec![0]);
        store.inner.write_secret(
            bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
            DRIVE_STORAGE_HINTS_KEY,
            r#"{"owner@example.com":{"create_request_id":"req-pending","create_requested_at":"2026-12-03T00:00:00Z"}}"#,
        ).unwrap();
        let provisioner = ScriptedProvisioner::workspace();
        let outcome = run(&provisioner, &FolderProbe::in_drive("x"), &store).await;
        assert!(
            matches!(
                outcome,
                SelectionOutcome::Failed {
                    state: ProviderResourceState::NotReady,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert!(create_drive_calls(&provisioner).is_empty());
        assert_eq!(store.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            load_hint(&store.inner, ACCOUNT)
                .unwrap()
                .create_request_id
                .as_deref(),
            Some("req-pending"),
            "the pending request id survives"
        );
    }

    #[test]
    fn transient_read_failure_during_read_modify_write_writes_nothing_or_reports_unknown() {
        // Failure on the pre-write read: nothing is written.
        let store = FlakyReadStore::failing(vec![0]);
        let hint = DriveStorageHint {
            shared_drive_id: Some("drive-1".into()),
            ..Default::default()
        };
        assert_eq!(
            store_hint(&store, ACCOUNT, &hint),
            Err(DriveHintError::Inaccessible)
        );
        assert_eq!(store.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Failure on the readback: durable state is reported unknown.
        let store = FlakyReadStore::failing(vec![1]);
        assert_eq!(
            store_hint(&store, ACCOUNT, &hint),
            Err(DriveHintError::ReadbackMismatch)
        );
    }

    #[test]
    fn storing_one_account_hint_retains_other_accounts() {
        let store = InMemorySecretsStore::new();
        let first = DriveStorageHint {
            shared_drive_id: Some("drive-a".into()),
            ..Default::default()
        };
        let second = DriveStorageHint {
            shared_drive_id: Some("drive-b".into()),
            ..Default::default()
        };
        store_hint(&store, "a@example.com", &first).unwrap();
        store_hint(&store, "B@Example.com", &second).unwrap();
        assert_eq!(load_hint(&store, "a@example.com").unwrap(), first);
        assert_eq!(load_hint(&store, "b@example.com").unwrap(), second);
    }

    #[tokio::test]
    async fn malformed_stored_hints_fail_closed_without_create_or_overwrite() {
        for raw in [
            "{not json",
            r#"{"owner@example.com":{"shared_drive_id":""}}"#,
            r#"{"owner@example.com":{"shared_drive_id":"d","create_request_id":"r"}}"#,
            r#"{"Owner@Example.com":{"shared_drive_id":"d"}}"#,
            r#"{"owner@example.com":{"create_requested_at":"2026-12-03T00:00:00Z"}}"#,
            r#"{"owner@example.com":{"owner_selected_at":"2026-12-03T00:00:00Z"}}"#,
            r#"{"owner@example.com":{"create_request_id":"r","owner_selected_at":"2026-12-03T00:00:00Z"}}"#,
            r#"{"owner@example.com":{"shared_drive_id":"d","unknown_field":1}}"#,
            r#"["owner@example.com"]"#,
        ] {
            let secrets = InMemorySecretsStore::new();
            write_raw_hints(&secrets, raw);
            let provisioner = ScriptedProvisioner::workspace();
            let outcome = run(&provisioner, &FolderProbe::in_drive("x"), &secrets).await;
            assert!(
                matches!(
                    outcome,
                    SelectionOutcome::Failed {
                        state: ProviderResourceState::ActionNeeded,
                        ..
                    }
                ),
                "{raw}: {outcome:?}"
            );
            assert!(create_drive_calls(&provisioner).is_empty(), "{raw}");
            assert_eq!(raw_hints(&secrets).as_deref(), Some(raw), "{raw}");
            assert_eq!(
                store_hint(&secrets, ACCOUNT, &DriveStorageHint::default()),
                Err(DriveHintError::Unreadable),
                "{raw}"
            );
        }
    }

    fn pending_hint(secrets: &dyn SecretsStore, requested_at: chrono::DateTime<chrono::Utc>) {
        store_hint(
            secrets,
            ACCOUNT,
            &DriveStorageHint {
                shared_drive_id: None,
                create_request_id: Some("req-lost".into()),
                create_requested_at: Some(requested_at),
                owner_selected_at: None,
                create_conflict_observed_at: Some(requested_at + chrono::Duration::minutes(1)),
            },
        )
        .unwrap();
    }

    fn select(id: &str) -> OwnerDriveSelection<'_> {
        OwnerDriveSelection {
            shared_drive_id: id,
            owner_confirmed: true,
        }
    }

    /// Make `facts` visible both to `drives.get` and to the name listing.
    fn visible(provisioner: &ScriptedProvisioner, facts: SharedDriveFacts) {
        provisioner.drives.lock().unwrap().push(facts.clone());
        provisioner.listed.lock().unwrap().push(facts);
    }

    fn recovered_drive(id: &str, created: chrono::DateTime<chrono::Utc>) -> SharedDriveFacts {
        SharedDriveFacts {
            created_time: Some(created),
            ..drive(id)
        }
    }

    #[tokio::test]
    async fn owner_recovery_binds_the_lost_drive_and_then_reuses_it() {
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        let secrets = InMemorySecretsStore::new();
        pending_hint(&secrets, requested_at);
        let provisioner = ScriptedProvisioner::workspace();
        visible(
            &provisioner,
            recovered_drive("lost-drive", requested_at + chrono::Duration::seconds(1)),
        );

        let bound = bind_owner_selected_shared_drive(
            &provisioner,
            &secrets,
            "token",
            select("lost-drive"),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(bound.id, "lost-drive");
        assert!(provisioner.calls().contains(&Call::VerifyDrive {
            drive_id: "lost-drive".into(),
            owner_email: "owner@example.com".into()
        }));
        assert_eq!(
            load_hint(&secrets, ACCOUNT).unwrap(),
            DriveStorageHint {
                shared_drive_id: Some("lost-drive".into()),
                create_request_id: None,
                create_requested_at: None,
                owner_selected_at: load_hint(&secrets, ACCOUNT).unwrap().owner_selected_at,
                create_conflict_observed_at: None,
            }
        );
        assert!(
            load_hint(&secrets, ACCOUNT)
                .unwrap()
                .owner_selected_at
                .is_some(),
            "the binding records that it was the owner's selection"
        );

        let outcome = run(&provisioner, &FolderProbe::in_drive("lost-drive"), &secrets).await;
        assert!(matches!(outcome, SelectionOutcome::Ready(_)), "{outcome:?}");
        assert!(create_drive_calls(&provisioner).is_empty());
    }

    #[tokio::test]
    async fn owner_recovery_refuses_unbindable_drives_and_keeps_the_request() {
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        let cases: Vec<(
            &str,
            Option<SharedDriveFacts>,
            Result<(), DriveProvisionError>,
        )> = vec![
            ("missing", None, Ok(())),
            (
                "older",
                Some(recovered_drive(
                    "older",
                    requested_at - chrono::Duration::seconds(1),
                )),
                Ok(()),
            ),
            (
                "renamed",
                Some(SharedDriveFacts {
                    name: "Someone else's drive".into(),
                    ..recovered_drive("renamed", requested_at)
                }),
                Ok(()),
            ),
            (
                "no-created-time",
                Some(SharedDriveFacts {
                    created_time: None,
                    ..drive("no-created-time")
                }),
                Ok(()),
            ),
            (
                "unusable",
                Some(SharedDriveFacts {
                    can_share: false,
                    ..recovered_drive("unusable", requested_at)
                }),
                Ok(()),
            ),
            (
                "foreign-organizer",
                Some(recovered_drive("foreign-organizer", requested_at)),
                Err(DriveProvisionError::Provider {
                    safe_message:
                        "Shared Drive contains an organizer outside the Product owner identity."
                            .into(),
                }),
            ),
            ("bad id/../x", None, Ok(())),
        ];
        for (id, visible, acl) in cases {
            let secrets = InMemorySecretsStore::new();
            pending_hint(&secrets, requested_at);
            let mut provisioner = ScriptedProvisioner::workspace();
            provisioner.drive_acl = acl;
            if let Some(facts) = visible {
                provisioner.drives.lock().unwrap().push(facts.clone());
                provisioner.listed.lock().unwrap().push(facts);
            }
            assert!(
                bind_owner_selected_shared_drive(
                    &provisioner,
                    &secrets,
                    "token",
                    select(id),
                    chrono::Utc::now()
                )
                .await
                .is_err(),
                "{id}"
            );
            let hint = load_hint(&secrets, ACCOUNT).unwrap();
            assert_eq!(hint.create_request_id.as_deref(), Some("req-lost"), "{id}");
            assert!(hint.shared_drive_id.is_none(), "{id}");
        }
    }

    #[tokio::test]
    async fn owner_recovery_requires_a_pending_request_for_the_connected_account() {
        let secrets = InMemorySecretsStore::new();
        let provisioner = ScriptedProvisioner::workspace();
        provisioner
            .drives
            .lock()
            .unwrap()
            .push(recovered_drive("any", chrono::Utc::now()));
        assert!(bind_owner_selected_shared_drive(
            &provisioner,
            &secrets,
            "token",
            select("any"),
            chrono::Utc::now()
        )
        .await
        .is_err());
        assert_eq!(load_hint(&secrets, ACCOUNT).unwrap(), Default::default());
    }

    #[tokio::test]
    async fn owner_recovery_write_failure_keeps_the_pending_request() {
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        // Write 0 seeds the pending hint; write 1 (the binding) fails.
        let secrets = FaultyStore::failing_write(1);
        pending_hint(&secrets, requested_at);
        let provisioner = ScriptedProvisioner::workspace();
        visible(&provisioner, recovered_drive("lost-drive", requested_at));
        assert!(bind_owner_selected_shared_drive(
            &provisioner,
            &secrets,
            "token",
            select("lost-drive"),
            chrono::Utc::now()
        )
        .await
        .is_err());
        assert_eq!(
            load_hint(&secrets, ACCOUNT)
                .unwrap()
                .create_request_id
                .as_deref(),
            Some("req-lost")
        );
    }

    /// The selection is refused, nothing is recorded and the request stays.
    async fn assert_selection_refused(
        provisioner: &ScriptedProvisioner,
        secrets: &InMemorySecretsStore,
        selection: OwnerDriveSelection<'_>,
    ) -> Refusal {
        let refused = bind_owner_selected_shared_drive(
            provisioner,
            secrets,
            "token",
            selection,
            chrono::Utc::now(),
        )
        .await
        .expect_err("selection must be refused");
        let hint = load_hint(secrets, ACCOUNT).unwrap();
        assert_eq!(hint.create_request_id.as_deref(), Some("req-lost"));
        assert!(hint.shared_drive_id.is_none() && hint.owner_selected_at.is_none());
        assert!(!provisioner
            .calls()
            .iter()
            .any(|call| matches!(call, Call::CreateDrive { .. } | Call::CreateFolder { .. })));
        refused
    }

    #[tokio::test]
    async fn selection_requires_an_observed_lost_create() {
        // The pending create may have failed before reaching Google; until a
        // retry reports the request id as used, no drive may be selected.
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        let secrets = InMemorySecretsStore::new();
        store_hint(
            &secrets,
            ACCOUNT,
            &DriveStorageHint {
                shared_drive_id: None,
                create_request_id: Some("req-lost".into()),
                create_requested_at: Some(requested_at),
                owner_selected_at: None,
                create_conflict_observed_at: None,
            },
        )
        .unwrap();
        let provisioner = ScriptedProvisioner::workspace();
        visible(&provisioner, recovered_drive("other-drive", requested_at));
        assert_selection_refused(&provisioner, &secrets, select("other-drive")).await;
        assert!(!provisioner
            .calls()
            .iter()
            .any(|call| matches!(call, Call::FindDrives(_) | Call::VerifyDrive { .. })));
    }

    #[tokio::test]
    async fn selection_counts_candidates_within_clock_skew_of_the_request() {
        // The daemon clock ran ahead: the real drive's Google createdTime is
        // a few minutes before the recorded request instant. It still counts
        // as a candidate, so a later drive is not mistaken for the only one.
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(30);
        let secrets = InMemorySecretsStore::new();
        pending_hint(&secrets, requested_at);
        let provisioner = ScriptedProvisioner::workspace();
        provisioner.listed.lock().unwrap().push(recovered_drive(
            "real-but-skewed",
            requested_at - chrono::Duration::minutes(4),
        ));
        visible(
            &provisioner,
            recovered_drive("later-drive", requested_at + chrono::Duration::minutes(2)),
        );
        assert_selection_refused(&provisioner, &secrets, select("later-drive")).await;
    }

    #[tokio::test]
    async fn unrelated_later_same_owner_drive_makes_selection_ambiguous() {
        // The owner (or anyone on their account) created a second drive named
        // "Bicameral" after the request was recorded. Both match name, time
        // and organizer; neither can be proven to be the lost create, so
        // selecting either is refused rather than inferred.
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        for chosen in ["lost-drive", "unrelated-later"] {
            let secrets = InMemorySecretsStore::new();
            pending_hint(&secrets, requested_at);
            let provisioner = ScriptedProvisioner::workspace();
            visible(
                &provisioner,
                recovered_drive("lost-drive", requested_at + chrono::Duration::seconds(1)),
            );
            visible(
                &provisioner,
                recovered_drive(
                    "unrelated-later",
                    requested_at + chrono::Duration::minutes(3),
                ),
            );
            let (state, _) = assert_selection_refused(&provisioner, &secrets, select(chosen)).await;
            assert_eq!(state, ProviderResourceState::ActionNeeded, "{chosen}");
            assert!(
                !provisioner
                    .calls()
                    .iter()
                    .any(|call| matches!(call, Call::VerifyDrive { .. })),
                "an ambiguous choice is refused before any further provider step"
            );
        }
    }

    #[tokio::test]
    async fn selection_ambiguity_counts_unusable_and_undated_candidates() {
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        let others = [
            SharedDriveFacts {
                can_add_children: false,
                ..recovered_drive("unusable-twin", requested_at)
            },
            SharedDriveFacts {
                created_time: None,
                ..drive("undated-twin")
            },
        ];
        for other in others {
            let secrets = InMemorySecretsStore::new();
            pending_hint(&secrets, requested_at);
            let provisioner = ScriptedProvisioner::workspace();
            visible(&provisioner, recovered_drive("lost-drive", requested_at));
            provisioner.listed.lock().unwrap().push(other.clone());
            assert_selection_refused(&provisioner, &secrets, select("lost-drive")).await;
        }
        // Older same-name drives cannot be the lost create and do not count.
        let secrets = InMemorySecretsStore::new();
        pending_hint(&secrets, requested_at);
        let provisioner = ScriptedProvisioner::workspace();
        visible(&provisioner, recovered_drive("lost-drive", requested_at));
        provisioner.listed.lock().unwrap().push(recovered_drive(
            "older-twin",
            requested_at - chrono::Duration::days(1),
        ));
        assert!(bind_owner_selected_shared_drive(
            &provisioner,
            &secrets,
            "token",
            select("lost-drive"),
            chrono::Utc::now()
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn selection_requires_explicit_confirmation_and_a_visible_listing() {
        let requested_at = chrono::Utc::now() - chrono::Duration::minutes(5);
        // Not confirmed: refused before any provider call.
        let secrets = InMemorySecretsStore::new();
        pending_hint(&secrets, requested_at);
        let provisioner = ScriptedProvisioner::workspace();
        visible(&provisioner, recovered_drive("lost-drive", requested_at));
        assert_selection_refused(
            &provisioner,
            &secrets,
            OwnerDriveSelection {
                shared_drive_id: "lost-drive",
                owner_confirmed: false,
            },
        )
        .await;
        assert!(provisioner.calls().is_empty());

        // `drives.get` sees the drive but the listing does not: the
        // uniqueness check cannot be made, so the selection is refused.
        let secrets = InMemorySecretsStore::new();
        pending_hint(&secrets, requested_at);
        let provisioner = ScriptedProvisioner::workspace();
        provisioner
            .drives
            .lock()
            .unwrap()
            .push(recovered_drive("lost-drive", requested_at));
        assert_selection_refused(&provisioner, &secrets, select("lost-drive")).await;
    }

    #[tokio::test]
    async fn live_name_listing_with_a_further_page_is_an_error() {
        let (base, _) = spawn_drive_stub(vec![(
            200,
            serde_json::json!({
                "nextPageToken": "more",
                "drives": [{
                    "id": "d1", "name": BICAMERAL_SHARED_DRIVE_NAME,
                    "createdTime": "2026-12-01T00:00:00Z",
                    "capabilities": {"canAddChildren": true, "canShare": true}
                }]
            }),
        )])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        assert!(live
            .find_shared_drives_by_name("token", BICAMERAL_SHARED_DRIVE_NAME)
            .await
            .is_err());
    }

    // ── Organizer drift and readiness revalidation ──

    #[tokio::test]
    async fn organizer_added_during_setup_prevents_ready() {
        let provisioner = ScriptedProvisioner::workspace();
        provisioner.drive_acl_sequence.lock().unwrap().extend([
            Ok(()),
            Err(DriveProvisionError::Provider {
                safe_message:
                    "Shared Drive contains an organizer outside the Product owner identity.".into(),
            }),
        ]);
        let outcome = run(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            &InMemorySecretsStore::new(),
        )
        .await;
        assert!(
            matches!(outcome, SelectionOutcome::Failed { .. }),
            "{outcome:?}"
        );
        let audits: Vec<usize> = provisioner
            .calls()
            .iter()
            .enumerate()
            .filter(|(_, call)| matches!(call, Call::VerifyDrive { .. }))
            .map(|(index, _)| index)
            .collect();
        let verify_folder = provisioner
            .calls()
            .iter()
            .position(|call| matches!(call, Call::VerifyFolder { .. }))
            .unwrap();
        assert_eq!(audits.len(), 2);
        assert!(audits[1] > verify_folder, "organizers are re-audited last");
    }

    fn ready_descriptor() -> ProviderResourceDescriptor {
        ProviderResourceDescriptor {
            provider: "google".into(),
            resource_kind: "drive_folder".into(),
            folder_id: "ledger-folder-1".into(),
            folder_display_name: "Bicameral ledger".into(),
            drive_id: Some("created-drive-1".into()),
            mime_type: DRIVE_FOLDER_MIME_TYPE.into(),
            can_add_children: true,
            can_list_children: Some(true),
        }
    }

    #[tokio::test]
    async fn revalidation_accepts_unchanged_storage_for_the_same_identity() {
        let provisioner = ScriptedProvisioner::workspace();
        revalidate_ledger_folder(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            "token",
            "owner@example.com",
            &ready_descriptor(),
        )
        .await
        .unwrap();
        let calls = provisioner.calls();
        assert!(calls.contains(&Call::VerifyFolder {
            folder_id: "ledger-folder-1".into(),
            owner_email: "owner@example.com".into()
        }));
        assert!(calls.contains(&Call::VerifyDrive {
            drive_id: "created-drive-1".into(),
            owner_email: "owner@example.com".into()
        }));
        // Revalidation never mutates provider state.
        assert!(!calls.iter().any(|call| matches!(
            call,
            Call::CreateDrive { .. }
                | Call::CreateFolder { .. }
                | Call::LimitFolder(_)
                | Call::GrantUser { .. }
                | Call::RevokeUser { .. }
        )));
    }

    #[tokio::test]
    async fn revalidation_refuses_a_replaced_google_credential() {
        let mut provisioner = ScriptedProvisioner::workspace();
        provisioner.account = Ok(DriveAccount {
            email: "someone-else@example.com".into(),
            can_create_drives: true,
        });
        let result = revalidate_ledger_folder(
            &provisioner,
            &FolderProbe::in_drive("created-drive-1"),
            "token",
            "owner@example.com",
            &ready_descriptor(),
        )
        .await;
        assert!(matches!(
            result,
            Err((ProviderResourceState::ActionNeeded, _))
        ));
        assert_eq!(provisioner.calls(), vec![Call::Account]);
    }

    #[tokio::test]
    async fn revalidation_refuses_acl_or_organizer_drift_and_wrong_drive() {
        let mut acl_drift = ScriptedProvisioner::workspace();
        acl_drift.verify = Err(DriveProvisionError::Provider {
            safe_message: "Ledger folder has an unexpected direct permission.".into(),
        });
        let mut organizer_drift = ScriptedProvisioner::workspace();
        organizer_drift.drive_acl = Err(DriveProvisionError::Provider {
            safe_message: "Shared Drive contains an organizer outside the Product owner identity."
                .into(),
        });
        for provisioner in [&acl_drift, &organizer_drift] {
            assert!(revalidate_ledger_folder(
                provisioner,
                &FolderProbe::in_drive("created-drive-1"),
                "token",
                "owner@example.com",
                &ready_descriptor(),
            )
            .await
            .is_err());
        }
        // The folder moved to another drive.
        assert!(revalidate_ledger_folder(
            &ScriptedProvisioner::workspace(),
            &FolderProbe::in_drive("another-drive"),
            "token",
            "owner@example.com",
            &ready_descriptor(),
        )
        .await
        .is_err());
        // A descriptor with no drive cannot be revalidated.
        let mut no_drive = ready_descriptor();
        no_drive.drive_id = None;
        assert!(revalidate_ledger_folder(
            &ScriptedProvisioner::workspace(),
            &FolderProbe::in_drive("created-drive-1"),
            "token",
            "owner@example.com",
            &no_drive,
        )
        .await
        .is_err());
    }

    // ── Live transport: classification, pagination and ambiguity ──

    fn owner_organizer() -> serde_json::Value {
        serde_json::json!({"type": "user", "emailAddress": "owner@example.com", "role": "organizer"})
    }

    #[tokio::test]
    async fn live_organizer_audit_rejects_unclassifiable_or_privileged_entries() {
        for extra in [
            serde_json::json!({"type": "user", "emailAddress": "x@example.com"}),
            serde_json::json!({"type": "user", "emailAddress": "x@example.com", "role": "superuser"}),
            serde_json::json!({"type": "user", "emailAddress": "x@example.com", "role": 7}),
            serde_json::json!({"type": "user", "emailAddress": "x@example.com", "role": "fileOrganizer"}),
            serde_json::json!({"type": "group", "emailAddress": "owner@example.com", "role": "organizer"}),
            serde_json::json!({"type": "domain", "domain": "example.com", "role": "organizer"}),
        ] {
            let (base, _) = spawn_drive_stub(vec![(
                200,
                serde_json::json!({"permissions": [owner_organizer(), extra.clone()]}),
            )])
            .await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.verify_shared_drive_organizers("token", "drive-1", "owner@example.com")
                    .await
                    .is_err(),
                "{extra}"
            );
        }
    }

    #[tokio::test]
    async fn live_organizer_audit_tolerates_recognized_non_privileged_members() {
        let (base, _) = spawn_drive_stub(vec![(
            200,
            serde_json::json!({"permissions": [
                owner_organizer(),
                {"type": "user", "emailAddress": "w@example.com", "role": "writer"},
                {"type": "domain", "domain": "example.com", "role": "reader"}
            ]}),
        )])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.verify_shared_drive_organizers("token", "drive-1", "owner@example.com")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn live_organizer_audit_rejects_malformed_or_cyclic_page_tokens() {
        for (token, next_pages) in [
            (serde_json::json!(42), vec![]),
            (serde_json::json!(""), vec![]),
            (serde_json::json!(null), vec![]),
            (
                serde_json::json!("p2"),
                vec![(
                    200,
                    serde_json::json!({"permissions": [], "nextPageToken": "p2"}),
                )],
            ),
        ] {
            let mut responses = vec![(
                200,
                serde_json::json!({"permissions": [owner_organizer()], "nextPageToken": token.clone()}),
            )];
            responses.extend(next_pages);
            let (base, _) = spawn_drive_stub(responses).await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.verify_shared_drive_organizers("token", "drive-1", "owner@example.com")
                    .await
                    .is_err(),
                "{token}"
            );
        }
    }

    #[tokio::test]
    async fn live_organizer_audit_follows_a_valid_token_past_an_empty_page() {
        let (base, recorded) = spawn_drive_stub(vec![
            (
                200,
                serde_json::json!({"permissions": [], "nextPageToken": "p2"}),
            ),
            (200, serde_json::json!({"permissions": [owner_organizer()]})),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.verify_shared_drive_organizers("token", "drive-1", "owner@example.com")
            .await
            .unwrap();
        let calls = recorded.lock().unwrap().clone();
        assert_eq!(query_pairs(&calls[1].query)["pageToken"], "p2");
    }

    fn limited_metadata(disabled: bool) -> serde_json::Value {
        serde_json::json!({
            "id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE,
            "inheritedPermissionsDisabled": disabled,
            "capabilities": {"canListChildren": true}
        })
    }

    #[tokio::test]
    async fn live_folder_audit_rejects_a_malformed_page_token() {
        for token in [
            serde_json::json!(5),
            serde_json::json!(""),
            serde_json::json!({}),
        ] {
            let (base, _) = spawn_drive_stub(vec![
                (200, limited_metadata(true)),
                (
                    200,
                    serde_json::json!({"permissions": [], "nextPageToken": token.clone()}),
                ),
                (200, limited_metadata(true)),
            ])
            .await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.verify_limited_folder("token", "folder-1", "owner@example.com")
                    .await
                    .is_err(),
                "{token}"
            );
        }
    }

    #[tokio::test]
    async fn live_direct_permission_listing_skips_inherited_and_normalizes() {
        let (base, _) = spawn_drive_stub(vec![
            (
                200,
                serde_json::json!({
                    "permissions": [
                        {"id": "inh", "type": "user", "role": "organizer",
                         "emailAddress": "owner@example.com",
                         "permissionDetails": [{"inherited": true}]},
                        {"id": "p-1", "type": "user", "role": "writer",
                         "emailAddress": "Alice@Example.com",
                         "permissionDetails": [{"inherited": false}]}
                    ],
                    "nextPageToken": "next"
                }),
            ),
            (
                200,
                serde_json::json!({"permissions": [
                    {"id": "p-2", "type": "domain", "role": "reader",
                     "permissionDetails": [{"inherited": true}, {"inherited": false}]}
                ]}),
            ),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        let direct = live
            .list_direct_permissions("token", "folder-1")
            .await
            .unwrap();
        assert_eq!(
            direct,
            vec![
                DirectPermission {
                    id: "p-1".into(),
                    kind: "user".into(),
                    role: "writer".into(),
                    email: Some("alice@example.com".into()),
                },
                DirectPermission {
                    id: "p-2".into(),
                    kind: "domain".into(),
                    role: "reader".into(),
                    email: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn live_ledger_folder_confirmation_requires_exact_limited_folder_in_drive() {
        let good = serde_json::json!({
            "id": "folder-1",
            "mimeType": crate::google_resource_selection::DRIVE_FOLDER_MIME_TYPE,
            "trashed": false,
            "driveId": "drive-1",
            "inheritedPermissionsDisabled": true
        });
        let (base, _) = spawn_drive_stub(vec![(200, good.clone())]).await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.confirm_ledger_folder("token", "folder-1", "drive-1")
            .await
            .unwrap();
        for (field, value) in [
            ("id", serde_json::json!("folder-2")),
            ("mimeType", serde_json::json!("application/json")),
            ("trashed", serde_json::json!(true)),
            ("trashed", serde_json::Value::Null),
            ("driveId", serde_json::json!("drive-2")),
            ("driveId", serde_json::Value::Null),
            ("inheritedPermissionsDisabled", serde_json::json!(false)),
            ("inheritedPermissionsDisabled", serde_json::Value::Null),
        ] {
            let mut body = good.clone();
            body[field] = value.clone();
            let (base, _) = spawn_drive_stub(vec![(200, body)]).await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.confirm_ledger_folder("token", "folder-1", "drive-1")
                    .await
                    .is_err(),
                "{field}={value}"
            );
        }
        let (base, _) = spawn_drive_stub(vec![(404, serde_json::json!({}))]).await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        assert!(live
            .confirm_ledger_folder("token", "folder-1", "drive-1")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn live_direct_permission_listing_rejects_unknown_types_roles_and_duplicates() {
        let direct = |id: &str, kind: &str, role: &str| {
            serde_json::json!({"id": id, "type": kind, "role": role,
                "emailAddress": "a@example.com",
                "permissionDetails": [{"inherited": false}]})
        };
        for permissions in [
            serde_json::json!([direct("p", "robot", "writer")]),
            serde_json::json!([direct("p", "user", "superuser")]),
            serde_json::json!([direct("p", "user", "writer"), direct("p", "user", "reader")]),
        ] {
            let (base, _) = spawn_drive_stub(vec![(
                200,
                serde_json::json!({"permissions": permissions.clone()}),
            )])
            .await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.list_direct_permissions("token", "folder-1")
                    .await
                    .is_err(),
                "{permissions}"
            );
        }
    }

    #[tokio::test]
    async fn live_direct_permission_listing_fails_closed_on_unclassifiable_entries() {
        for page in [
            serde_json::json!({}),
            serde_json::json!({"permissions": [{"id": "p", "type": "user", "role": "writer",
                "emailAddress": "a@example.com"}]}),
            serde_json::json!({"permissions": [{"id": "p", "type": "user", "role": "writer",
                "emailAddress": "a@example.com", "permissionDetails": [{}]}]}),
            serde_json::json!({"permissions": [{"id": " ", "type": "user", "role": "writer",
                "emailAddress": "a@example.com", "permissionDetails": [{"inherited": false}]}]}),
            serde_json::json!({"permissions": [{"id": "p", "type": "group", "role": "writer",
                "permissionDetails": [{"inherited": false}]}]}),
            serde_json::json!({"permissions": [{"id": "p", "type": "user",
                "emailAddress": "a@example.com", "permissionDetails": [{"inherited": false}]}]}),
            serde_json::json!({"permissions": [], "nextPageToken": ""}),
        ] {
            let (base, _) = spawn_drive_stub(vec![(200, page.clone())]).await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.list_direct_permissions("token", "folder-1")
                    .await
                    .is_err(),
                "{page}"
            );
        }
    }

    #[tokio::test]
    async fn live_folder_audit_detects_inheritance_re_enabled_during_enumeration() {
        let (base, _) = spawn_drive_stub(vec![
            (200, limited_metadata(true)),
            (
                200,
                serde_json::json!({"permissions": [{
                    "type": "domain", "role": "reader",
                    "permissionDetails": [{"inherited": true}]
                }]}),
            ),
            (200, limited_metadata(false)),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        assert!(live
            .verify_limited_folder("token", "folder-1", "owner@example.com")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn live_folder_audit_rejects_trashed_or_substituted_folders() {
        for metadata in [
            serde_json::json!({"id": "folder-1", "mimeType": DRIVE_FOLDER_MIME_TYPE, "trashed": true,
                "inheritedPermissionsDisabled": true, "capabilities": {"canListChildren": true}}),
            serde_json::json!({"id": "folder-2", "mimeType": DRIVE_FOLDER_MIME_TYPE,
                "inheritedPermissionsDisabled": true, "capabilities": {"canListChildren": true}}),
        ] {
            let (base, _) = spawn_drive_stub(vec![(200, metadata.clone())]).await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                live.verify_limited_folder("token", "folder-1", "owner@example.com")
                    .await
                    .is_err(),
                "{metadata}"
            );
        }
    }

    #[tokio::test]
    async fn live_grant_reports_ambiguous_outcomes_as_unresolved() {
        for (status, body) in [
            (
                200,
                serde_json::json!({"id": "  ", "type": "user", "role": "writer", "emailAddress": "member@example.com"}),
            ),
            (
                200,
                serde_json::json!({"type": "user", "role": "writer", "emailAddress": "member@example.com"}),
            ),
            (
                200,
                serde_json::json!({"id": "p", "type": "user", "role": "reader", "emailAddress": "member@example.com"}),
            ),
            (
                200,
                serde_json::json!({"id": "p", "type": "user", "role": "writer", "emailAddress": "other@example.com"}),
            ),
            (503, serde_json::json!({})),
        ] {
            let (base, _) = spawn_drive_stub(vec![(status, body.clone())]).await;
            let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
            assert!(
                matches!(
                    live.grant_member_access("token", "folder-1", "member@example.com")
                        .await,
                    Err(DriveProvisionError::Unresolved { .. })
                ),
                "{status} {body}"
            );
        }
        // A definite client-side refusal is not ambiguous.
        let (base, _) = spawn_drive_stub(vec![(403, serde_json::json!({}))]).await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        assert_eq!(
            live.grant_member_access("token", "folder-1", "member@example.com")
                .await,
            Err(DriveProvisionError::Refused)
        );
        // A grant to an unreachable provider is ambiguous too.
        let live = HttpDriveStorageProvisioner::with_base_url(
            reqwest::Client::new(),
            "http://127.0.0.1:9/drive/v3",
        );
        assert!(matches!(
            live.grant_member_access("token", "folder-1", "member@example.com")
                .await,
            Err(DriveProvisionError::Unresolved { .. })
        ));
    }

    #[tokio::test]
    async fn live_revoke_is_idempotent_and_ambiguous_on_server_error() {
        let (base, _) = spawn_drive_stub(vec![
            (404, serde_json::json!({})),
            (500, serde_json::json!({})),
        ])
        .await;
        let live = HttpDriveStorageProvisioner::with_base_url(reqwest::Client::new(), base);
        live.revoke_member_access("token", "folder-1", "gone")
            .await
            .unwrap();
        assert!(matches!(
            live.revoke_member_access("token", "folder-1", "p").await,
            Err(DriveProvisionError::Unresolved { .. })
        ));
    }

    #[test]
    fn member_email_rejects_extra_separators_and_malformed_domains() {
        for bad in [
            "a@b@example.com",
            "@example.com",
            "a@.example.com",
            "a@example.com.",
            "a@exa mple.com",
            "a@",
        ] {
            assert_eq!(validated_member_email(bad), None, "{bad}");
        }
        assert_eq!(
            validated_member_email("  Member@Example.COM ").as_deref(),
            Some("member@example.com")
        );
    }
}
