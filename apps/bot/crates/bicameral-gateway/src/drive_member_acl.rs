//! Reconcile a Product ledger folder's direct Drive permissions with a
//! supplied set of authorized Product members (#111, Workstream C).
//!
//! Authority boundary: this module is the provider-side *mechanism* only.
//! It never decides who is a member. The caller supplies the desired set,
//! and that set must come from verified canonical Product membership bound
//! to a verified Google identity. That source does not exist yet: the
//! canonical `ProductMembership` fact carries no Google identity and there
//! is no canonical revocation event (#51, #105, #106, ARCH-0007 revision).
//! Until that contract is accepted, nothing in the daemon calls
//! [`reconcile_member_acl`] from a route, ticket or browser input.
//!
//! What the mechanism guarantees, given a desired set:
//! - Bound: it acts only on a [`LedgerFolderBinding`] built from daemon
//!   provisioning output (folder, Shared Drive, owner), never on a supplied
//!   id. Before the run, immediately before every individual revocation
//!   and every individual grant, and around final verification it
//!   confirms live that the credential is the owner's, the
//!   folder is exactly the bound folder, not trashed, limited
//!   (`inheritedPermissionsDisabled`) and located in the bound drive, and
//!   that the drive has no foreign organizer.
//! - Serialized within this daemon: the caller must hold the daemon's Drive
//!   ACL lock for the whole run; the guard is a parameter. Google does not
//!   support concurrent permission changes from several clients; changes
//!   made outside the daemon are detected (barrier, final verification),
//!   not prevented.
//! - Revocation barrier: every unexpected direct permission is revoked
//!   first. No grant is sent while any revocation was refused or is
//!   unresolved, or while a fresh enumeration still shows any permission
//!   other than the owner and the kept member grants. The run then reports
//!   `grants_withheld` and keeps its intents for the next run.
//! - Write-ahead: every intended mutation is durably recorded (and read
//!   back) before the provider call; an unrecorded intent sends nothing.
//!   An unreadable journal store is never treated as an empty journal.
//! - Crash and ambiguity safe: a pending intent is resolved on the next run
//!   by observing the folder ACL, never by assuming success or failure, so
//!   a retry neither duplicates a grant nor forgets an applied one.
//! - Verified: success requires a fresh full enumeration whose direct
//!   permissions are exactly the owner plus the recorded writer grant per
//!   member, with the identity, folder-scope and organizer checks passing
//!   before and after it. Provider-side propagation of a revocation is not
//!   measured here.
//!
//! Activation note: the owner-only ledger revalidation that gates the first
//! canonical write (`revalidate_ledger_folder`) rejects any direct
//! non-owner grant. Once member grants exist it must instead accept exactly
//! the journaled member set; that change belongs to the activation work and
//! is deliberately not made while this mechanism is disconnected.

use crate::google_drive_provisioning::{
    validated_member_email, DirectPermission, DriveProvisionError, DriveStorageProvisioner,
};
use std::collections::{BTreeMap, BTreeSet};

/// Secrets-store key for the per-folder ACL journal (non-secret routing
/// data stored beside the Google connection, like the provisioning hints).
pub const DRIVE_MEMBER_ACL_JOURNAL_KEY: &str = "drive_member_acl_journal_v1";

/// One authorized member the folder should grant writer access to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredMember {
    /// Canonical membership reference (the membership event id).
    pub member_ref: String,
    /// Verified Google account of the member.
    pub google_account: String,
}

/// Durable state of one member's folder permission.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MemberAclState {
    /// A grant was recorded as intended; its provider outcome is unknown.
    GrantPending,
    /// The provider confirmed (or a later enumeration observed) this id.
    Granted { permission_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberAclBinding {
    pub google_account: String,
    pub state: MemberAclState,
}

/// Durable ACL journal for one ledger folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderAclJournal {
    /// Google account that owns the folder; fixed on first use.
    pub owner_google_account: String,
    /// Shared Drive the folder is bound to; fixed on first use.
    pub drive_id: String,
    /// Member bindings keyed by canonical membership reference.
    #[serde(default)]
    pub members: BTreeMap<String, MemberAclBinding>,
    /// Direct permission ids whose removal was intended but not confirmed.
    #[serde(default)]
    pub pending_revocations: BTreeSet<String>,
}

/// Why a reconciliation stopped. Errors detected before the first provider
/// mutation (invalid desired set, identity or scope mismatch, unreadable
/// journal) change nothing. A journal or scope failure *after* revocations
/// began can leave some already applied; every such intent was journaled
/// before its provider call, so the next run resolves it by enumeration.
/// Treat an error as "state unknown, reconcile again", never as "unchanged".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclReconcileError {
    /// The desired set is malformed (invalid identity, the owner listed as
    /// a member, or two members sharing one Google identity).
    InvalidDesiredSet(String),
    /// The connected Google account is not the folder's recorded owner, or
    /// the journal was recorded for another owner or drive.
    IdentityMismatch,
    /// The folder is not the bound limited folder in the bound drive.
    FolderScope(String),
    /// The Shared Drive has a privileged member other than the owner.
    OrganizerAuditFailed(String),
    /// The journal is unreadable, or could not be written and read back.
    Journal(String),
    /// The provider could not be read.
    Provider(String),
}

/// Outcome of one reconciliation run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AclReconcileReport {
    /// Members granted in this run (membership references).
    pub granted: Vec<String>,
    /// Members whose existing grant was adopted from observation.
    pub adopted: Vec<String>,
    /// Direct permission ids removed in this run.
    pub revoked: Vec<String>,
    /// Mutations whose provider outcome is unknown; retry reconciles them.
    pub unresolved: Vec<String>,
    /// Mutations the provider definitely refused.
    pub refused: Vec<String>,
    /// True when no grant was attempted because a revocation was refused or
    /// unresolved, or unexpected access remained after revocation.
    pub grants_withheld: bool,
    /// True only when the final enumeration matched the desired set
    /// exactly and the identity, folder-scope and organizer checks passed.
    pub verified: bool,
}

type Journals = BTreeMap<String, FolderAclJournal>;

fn journal_error(message: &str) -> AclReconcileError {
    AclReconcileError::Journal(message.to_string())
}

fn load_journals(
    secrets: &dyn bicameral_config::SecretsStore,
) -> Result<Journals, AclReconcileError> {
    // Only an explicitly absent record is an empty journal; an unreadable
    // store must not be mistaken for "no recorded intents".
    let Some(raw) = secrets
        .read_secret_checked(
            bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
            DRIVE_MEMBER_ACL_JOURNAL_KEY,
        )
        .map_err(|_| journal_error("The Drive member-access journal could not be read."))?
    else {
        return Ok(Journals::new());
    };
    let journals: Journals = serde_json::from_str(&raw)
        .map_err(|_| journal_error("The recorded Drive member-access journal is unreadable."))?;
    for journal in journals.values() {
        let well_formed = validated_member_email(&journal.owner_google_account).as_deref()
            == Some(journal.owner_google_account.as_str())
            && journal.members.iter().all(|(member_ref, binding)| {
                !member_ref.trim().is_empty()
                    && validated_member_email(&binding.google_account).as_deref()
                        == Some(binding.google_account.as_str())
                    && match &binding.state {
                        MemberAclState::GrantPending => true,
                        MemberAclState::Granted { permission_id } => {
                            !permission_id.trim().is_empty()
                        }
                    }
            })
            && !journal.drive_id.trim().is_empty()
            && journal
                .pending_revocations
                .iter()
                .all(|id| !id.trim().is_empty())
            && journal_bindings_unique(journal);
        if !well_formed {
            return Err(journal_error(
                "The recorded Drive member-access journal is inconsistent.",
            ));
        }
    }
    Ok(journals)
}

/// One binding per Google account and one member per permission id. A
/// member's granted id may also be pending revocation (being removed).
fn journal_bindings_unique(journal: &FolderAclJournal) -> bool {
    let mut accounts = BTreeSet::new();
    let mut permission_ids = BTreeSet::new();
    for entry in journal.members.values() {
        if !accounts.insert(entry.google_account.as_str()) {
            return false;
        }
        if let MemberAclState::Granted { permission_id } = &entry.state {
            if !permission_ids.insert(permission_id.as_str()) {
                return false;
            }
        }
    }
    true
}

fn load_journal(
    secrets: &dyn bicameral_config::SecretsStore,
    folder_id: &str,
) -> Result<Option<FolderAclJournal>, AclReconcileError> {
    Ok(load_journals(secrets)?.remove(folder_id))
}

/// Persist one folder's journal and confirm it by reading it back.
fn store_journal(
    secrets: &dyn bicameral_config::SecretsStore,
    folder_id: &str,
    journal: &FolderAclJournal,
) -> Result<(), AclReconcileError> {
    let mut journals = load_journals(secrets)?;
    journals.insert(folder_id.to_string(), journal.clone());
    let raw = serde_json::to_string(&journals).map_err(|_| {
        journal_error("Bicameral could not encode the Drive member-access journal.")
    })?;
    secrets
        .write_secret(
            bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
            DRIVE_MEMBER_ACL_JOURNAL_KEY,
            &raw,
        )
        .map_err(|_| journal_error("Bicameral could not record Drive member-access state."))?;
    match load_journal(secrets, folder_id) {
        Ok(Some(read_back)) if read_back == *journal => Ok(()),
        _ => Err(journal_error(
            "Bicameral could not confirm the recorded Drive member-access state.",
        )),
    }
}

/// Read the journal recorded for a folder, if any.
pub fn recorded_folder_acl(
    secrets: &dyn bicameral_config::SecretsStore,
    folder_id: &str,
) -> Result<Option<FolderAclJournal>, AclReconcileError> {
    load_journal(secrets, folder_id)
}

fn provider_message(error: &DriveProvisionError) -> String {
    match error {
        DriveProvisionError::CredentialRejected => {
            "Google rejected the connection credential.".into()
        }
        DriveProvisionError::Refused => "Google Drive refused the request.".into(),
        DriveProvisionError::AlreadyExists => "Google Drive reported a conflict.".into(),
        DriveProvisionError::Provider { safe_message }
        | DriveProvisionError::Network { safe_message }
        | DriveProvisionError::Unresolved { safe_message } => safe_message.clone(),
    }
}

fn is_member_writer(permission: &DirectPermission, email: &str) -> bool {
    permission.kind == "user"
        && permission.role == "writer"
        && permission.email.as_deref() == Some(email)
}

fn is_owner(permission: &DirectPermission, owner: &str) -> bool {
    permission.kind == "user" && permission.email.as_deref() == Some(owner)
}

/// Validate and normalize the desired set: email → member reference.
fn desired_by_email(
    owner: &str,
    desired: &[DesiredMember],
) -> Result<BTreeMap<String, String>, AclReconcileError> {
    let mut by_email = BTreeMap::new();
    let mut refs = BTreeSet::new();
    for member in desired {
        let member_ref = member.member_ref.trim();
        let email = validated_member_email(&member.google_account).ok_or_else(|| {
            AclReconcileError::InvalidDesiredSet(
                "A member identity is not a valid Google account.".into(),
            )
        })?;
        if member_ref.is_empty() || !refs.insert(member_ref.to_string()) {
            return Err(AclReconcileError::InvalidDesiredSet(
                "Each member needs one unique membership reference.".into(),
            ));
        }
        if email == owner {
            return Err(AclReconcileError::InvalidDesiredSet(
                "The folder owner is not granted as a member.".into(),
            ));
        }
        if by_email.insert(email, member_ref.to_string()).is_some() {
            return Err(AclReconcileError::InvalidDesiredSet(
                "Two members cannot share one Google identity.".into(),
            ));
        }
    }
    Ok(by_email)
}

/// The daemon-owned identity of one Product ledger folder: the folder, the
/// Shared Drive it must live in, and the Google account that owns it.
///
/// Built only from daemon provisioning output, never from a route, ticket
/// or browser value, so a caller cannot point reconciliation at a foreign
/// folder or drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerFolderBinding {
    folder_id: String,
    drive_id: String,
    owner_google_account: String,
}

impl LedgerFolderBinding {
    /// Bind to a ledger the daemon provisioned and validated.
    pub fn from_provisioned(
        ledger: &crate::google_drive_provisioning::ProvisionedLedger,
    ) -> Option<Self> {
        let drive_id = ledger.descriptor.drive_id.clone()?;
        let owner = validated_member_email(&ledger.owner_google_account)?;
        if ledger.descriptor.folder_id.trim().is_empty() || drive_id.trim().is_empty() {
            return None;
        }
        Some(Self {
            folder_id: ledger.descriptor.folder_id.clone(),
            drive_id,
            owner_google_account: owner,
        })
    }

    pub fn folder_id(&self) -> &str {
        &self.folder_id
    }

    pub fn drive_id(&self) -> &str {
        &self.drive_id
    }

    pub fn owner_google_account(&self) -> &str {
        &self.owner_google_account
    }

    #[cfg(test)]
    pub(crate) fn for_tests(folder_id: &str, drive_id: &str, owner: &str) -> Self {
        Self {
            folder_id: folder_id.into(),
            drive_id: drive_id.into(),
            owner_google_account: owner.into(),
        }
    }
}

fn provider_error(error: DriveProvisionError) -> AclReconcileError {
    AclReconcileError::Provider(provider_message(&error))
}

/// Confirm, live, that the credential is the owner's, the folder is the
/// bound limited folder in the bound drive, and no foreign organizer exists.
async fn confirm_scope(
    provisioner: &dyn DriveStorageProvisioner,
    access_token: &str,
    binding: &LedgerFolderBinding,
) -> Result<(), AclReconcileError> {
    let account = provisioner
        .account(access_token)
        .await
        .map_err(provider_error)?;
    if validated_member_email(&account.email).as_deref()
        != Some(binding.owner_google_account.as_str())
    {
        return Err(AclReconcileError::IdentityMismatch);
    }
    provisioner
        .confirm_ledger_folder(access_token, &binding.folder_id, &binding.drive_id)
        .await
        .map_err(|error| AclReconcileError::FolderScope(provider_message(&error)))?;
    // A foreign organizer can read limited folders regardless of the ACL;
    // member scoping is not achievable, so nothing is changed.
    provisioner
        .verify_shared_drive_organizers(
            access_token,
            &binding.drive_id,
            &binding.owner_google_account,
        )
        .await
        .map_err(|error| AclReconcileError::OrganizerAuditFailed(provider_message(&error)))
}

/// Enumerate direct permissions and reject duplicated ids.
async fn enumerate(
    provisioner: &dyn DriveStorageProvisioner,
    access_token: &str,
    folder_id: &str,
) -> Result<Vec<DirectPermission>, AclReconcileError> {
    let observed = provisioner
        .list_direct_permissions(access_token, folder_id)
        .await
        .map_err(provider_error)?;
    let mut ids = BTreeSet::new();
    if observed.iter().any(|p| !ids.insert(p.id.as_str())) {
        return Err(AclReconcileError::Provider(
            "Google Drive listed one permission twice.".into(),
        ));
    }
    Ok(observed)
}

/// Direct permissions that are neither the owner nor an allowed member
/// writer id.
fn unexpected<'a>(
    observed: &'a [DirectPermission],
    owner: &str,
    allowed: &BTreeMap<String, String>,
) -> Vec<&'a DirectPermission> {
    observed
        .iter()
        .filter(|p| !is_owner(p, owner))
        .filter(|p| {
            !allowed
                .iter()
                .any(|(email, id)| *id == p.id && is_member_writer(p, email))
        })
        .collect()
}

/// Reconcile the bound folder's direct permissions to exactly the owner
/// plus one writer grant per desired member. See the module documentation
/// for the guarantees and the authority boundary.
///
/// `_serialized` must be a guard of the daemon's Drive ACL lock
/// (`AppState::drive_provisioning_lock`), held for the whole run. It
/// serializes this daemon only: Google does not support concurrent
/// permission changes from several clients, and changes made outside the
/// daemon are detected by the barrier and final verification, not
/// prevented.
pub async fn reconcile_member_acl(
    _serialized: &tokio::sync::MutexGuard<'_, ()>,
    provisioner: &dyn DriveStorageProvisioner,
    secrets: &dyn bicameral_config::SecretsStore,
    access_token: &str,
    binding: &LedgerFolderBinding,
    desired: &[DesiredMember],
) -> Result<AclReconcileReport, AclReconcileError> {
    let owner = binding.owner_google_account.clone();
    let folder_id = binding.folder_id.as_str();
    let desired = desired_by_email(&owner, desired)?;

    let mut journal = match load_journal(secrets, folder_id)? {
        Some(journal)
            if journal.owner_google_account != owner || journal.drive_id != binding.drive_id =>
        {
            return Err(AclReconcileError::IdentityMismatch)
        }
        Some(journal) => journal,
        None => FolderAclJournal {
            owner_google_account: owner.clone(),
            drive_id: binding.drive_id.clone(),
            ..Default::default()
        },
    };

    // Scope gate before any mutation.
    confirm_scope(provisioner, access_token, binding).await?;
    let mut report = AclReconcileReport::default();
    let observed = enumerate(provisioner, access_token, folder_id).await?;
    let observed_ids: BTreeSet<&str> = observed.iter().map(|p| p.id.as_str()).collect();

    // 1. Resolve recorded state against what the provider shows now.
    for (member_ref, binding_entry) in journal.members.clone() {
        let observed_writer = observed
            .iter()
            .find(|p| is_member_writer(p, &binding_entry.google_account));
        match (&binding_entry.state, observed_writer) {
            // A grant whose outcome was unknown (crash or ambiguous answer)
            // took effect: adopt the observed id rather than granting again.
            (MemberAclState::GrantPending, Some(permission)) => {
                journal.members.insert(
                    member_ref.clone(),
                    MemberAclBinding {
                        google_account: binding_entry.google_account.clone(),
                        state: MemberAclState::Granted {
                            permission_id: permission.id.clone(),
                        },
                    },
                );
                report.adopted.push(member_ref);
            }
            // It did not take effect: forget the intent; step 3 decides anew.
            (MemberAclState::GrantPending, None) => {
                journal.members.remove(&member_ref);
            }
            // A recorded grant that no longer exists (external removal).
            (MemberAclState::Granted { permission_id }, _)
                if !observed_ids.contains(permission_id.as_str()) =>
            {
                journal.members.remove(&member_ref);
            }
            (MemberAclState::Granted { .. }, _) => {}
        }
    }
    journal
        .pending_revocations
        .retain(|id| observed_ids.contains(id.as_str()));
    store_journal(secrets, folder_id, &journal)?;

    // 2. Choose the one writer grant kept per desired member (the recorded
    // id when several exist); every other direct permission is revoked.
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    for permission in &observed {
        let Some(email) = permission.email.as_deref() else {
            continue;
        };
        // A permission whose removal is pending stays slated for removal
        // even if its member is desired again: it is revoked and re-granted,
        // never silently re-adopted while its removal is unresolved.
        if is_owner(permission, &owner)
            || !desired.contains_key(email)
            || !is_member_writer(permission, email)
            || journal.pending_revocations.contains(&permission.id)
        {
            continue;
        }
        let recorded = journal.members.values().any(|entry| {
            entry.google_account == email
                && entry.state
                    == MemberAclState::Granted {
                        permission_id: permission.id.clone(),
                    }
        });
        if recorded || !kept.contains_key(email) {
            kept.insert(email.to_string(), permission.id.clone());
        }
    }
    for permission in unexpected(&observed, &owner, &kept) {
        // Scope gate before every destructive mutation: identity, folder,
        // drive, limited access and organizers are re-confirmed live, so a
        // drift after an earlier revocation stops the run before the next.
        confirm_scope(provisioner, access_token, binding).await?;
        journal.pending_revocations.insert(permission.id.clone());
        store_journal(secrets, folder_id, &journal)?;
        match provisioner
            .revoke_member_access(access_token, folder_id, &permission.id)
            .await
        {
            Ok(()) => {
                journal.pending_revocations.remove(&permission.id);
                journal.members.retain(|_, entry| {
                    entry.state
                        != MemberAclState::Granted {
                            permission_id: permission.id.clone(),
                        }
                });
                store_journal(secrets, folder_id, &journal)?;
                report.revoked.push(permission.id.clone());
            }
            Err(DriveProvisionError::Unresolved { .. })
            | Err(DriveProvisionError::Network { .. }) => {
                report.unresolved.push(format!("revoke:{}", permission.id));
            }
            Err(_) => report.refused.push(format!("revoke:{}", permission.id)),
        }
    }

    // Drop bindings for members no longer desired (their grants were revoked
    // above, or are pending revocation and tracked by id).
    let desired_refs: BTreeSet<&String> = desired.values().collect();
    let before = journal.members.len();
    journal
        .members
        .retain(|member_ref, _| desired_refs.contains(member_ref));
    if journal.members.len() != before {
        store_journal(secrets, folder_id, &journal)?;
    }

    // Revocation barrier: no grant while any removal was refused or is
    // unresolved, or while a fresh enumeration still shows any permission
    // other than the owner and the kept member grants (delayed propagation,
    // concurrent external change, or a revocation that reported success but
    // did not take effect). Intents stay journaled for the next run.
    if !report.unresolved.is_empty() || !report.refused.is_empty() {
        report.grants_withheld = true;
        return Ok(report);
    }
    confirm_scope(provisioner, access_token, binding).await?;
    let fresh = enumerate(provisioner, access_token, folder_id).await?;
    let remaining: Vec<String> = unexpected(&fresh, &owner, &kept)
        .into_iter()
        .map(|p| p.id.clone())
        .collect();
    if !remaining.is_empty() || kept.values().any(|id| !fresh.iter().any(|p| &p.id == id)) {
        for id in remaining {
            journal.pending_revocations.insert(id);
        }
        store_journal(secrets, folder_id, &journal)?;
        report.grants_withheld = true;
        return Ok(report);
    }

    // 3. Grant each desired member that has no kept writer grant.
    for (email, member_ref) in &desired {
        if let Some(permission_id) = kept.get(email) {
            let entry = MemberAclBinding {
                google_account: email.clone(),
                state: MemberAclState::Granted {
                    permission_id: permission_id.clone(),
                },
            };
            if journal.members.get(member_ref) != Some(&entry) {
                journal.members.insert(member_ref.clone(), entry);
                store_journal(secrets, folder_id, &journal)?;
                if !report.adopted.contains(member_ref) {
                    report.adopted.push(member_ref.clone());
                }
            }
            continue;
        }
        // Scope gate before every provider grant: a change to identity,
        // folder, drive, limited access or organizers after an earlier
        // grant stops the run before the next one. Nothing is journaled
        // for a grant that is not sent. This narrows, but cannot close,
        // the race with changes made outside the daemon.
        confirm_scope(provisioner, access_token, binding).await?;
        journal.members.insert(
            member_ref.clone(),
            MemberAclBinding {
                google_account: email.clone(),
                state: MemberAclState::GrantPending,
            },
        );
        store_journal(secrets, folder_id, &journal)?;
        match provisioner
            .grant_member_access(access_token, folder_id, email)
            .await
        {
            Ok(permission_id) => {
                journal.members.insert(
                    member_ref.clone(),
                    MemberAclBinding {
                        google_account: email.clone(),
                        state: MemberAclState::Granted { permission_id },
                    },
                );
                store_journal(secrets, folder_id, &journal)?;
                report.granted.push(member_ref.clone());
            }
            // Outcome unknown: the mutation may still be in flight. Keep
            // the pending intent and stop: no further grant is sent until
            // the next run has resolved this one by observation.
            Err(DriveProvisionError::Unresolved { .. })
            | Err(DriveProvisionError::Network { .. }) => {
                report.unresolved.push(format!("grant:{member_ref}"));
                report.grants_withheld = true;
                break;
            }
            Err(_) => {
                journal.members.remove(member_ref);
                store_journal(secrets, folder_id, &journal)?;
                report.refused.push(format!("grant:{member_ref}"));
            }
        }
    }

    // 4. Verify identity, scope and the exact effective direct ACL.
    report.verified = report.unresolved.is_empty()
        && report.refused.is_empty()
        && verify_exact_acl(provisioner, access_token, binding, &journal).await;
    Ok(report)
}

/// True when the credential is still the owner's, the folder is still the
/// bound limited folder in the bound drive with no foreign organizer, and
/// its direct permissions are exactly the owner plus the recorded writer
/// grant of every journaled member. Scope is confirmed before and after the
/// enumeration so a change during it is not missed.
async fn verify_exact_acl(
    provisioner: &dyn DriveStorageProvisioner,
    access_token: &str,
    binding: &LedgerFolderBinding,
    journal: &FolderAclJournal,
) -> bool {
    if !journal.pending_revocations.is_empty()
        || confirm_scope(provisioner, access_token, binding)
            .await
            .is_err()
    {
        return false;
    }
    let Ok(observed) = enumerate(provisioner, access_token, &binding.folder_id).await else {
        return false;
    };
    let mut expected: BTreeMap<String, String> = BTreeMap::new();
    for entry in journal.members.values() {
        match &entry.state {
            MemberAclState::Granted { permission_id } => {
                expected.insert(entry.google_account.clone(), permission_id.clone());
            }
            MemberAclState::GrantPending => return false,
        }
    }
    let present = expected
        .values()
        .all(|id| observed.iter().any(|p| &p.id == id));
    present
        && unexpected(&observed, &binding.owner_google_account, &expected).is_empty()
        && confirm_scope(provisioner, access_token, binding)
            .await
            .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_drive_provisioning::{DriveAccount, ProvisionFuture, SharedDriveFacts};
    use bicameral_config::{InMemorySecretsStore, SecretsStore};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    const OWNER: &str = "owner@example.com";
    const FOLDER: &str = "ledger-folder-1";
    const DRIVE: &str = "drive-1";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Apply,
        /// The provider applies the change but the answer is lost.
        ApplyUnresolved,
        /// The provider does not apply the change and the answer is lost.
        LostUnresolved,
        Refuse,
        /// The provider reports success but the change does not take effect
        /// (delayed propagation or a lying response).
        AckNoEffect,
    }

    /// Stateful folder-ACL model. Panics if two mutations overlap, which
    /// would mean reconciliation was not serialized.
    struct AclModel {
        account_email: Mutex<String>,
        perms: Mutex<Vec<DirectPermission>>,
        next_id: AtomicUsize,
        grant_mode: Mutex<Mode>,
        revoke_mode: Mutex<Mode>,
        organizers_ok: Mutex<bool>,
        in_flight: AtomicUsize,
        mutations: AtomicUsize,
        pause: std::time::Duration,
        folder_drive: Mutex<String>,
        folder_limited: Mutex<bool>,
        grant_calls: AtomicUsize,
        list_calls: AtomicUsize,
        /// Permission injected externally just before the given list call.
        inject_before_list: Mutex<Option<(usize, DirectPermission)>>,
        /// Limited access is lifted externally right after the given list
        /// call (0-based), i.e. in the middle of a run.
        unlimit_after_list: Mutex<Option<usize>>,
        /// Limited access is lifted externally right after the given
        /// (0-based) grant call has applied.
        unlimit_after_grant: Mutex<Option<usize>>,
        /// A foreign organizer appears right after the given (0-based)
        /// revoke call has applied.
        foreign_organizer_after_revoke: Mutex<Option<usize>>,
        revoke_calls: AtomicUsize,
    }

    impl AclModel {
        fn new() -> Self {
            Self {
                account_email: Mutex::new(OWNER.into()),
                perms: Mutex::new(vec![perm("owner-perm", "user", "organizer", Some(OWNER))]),
                next_id: AtomicUsize::new(1),
                grant_mode: Mutex::new(Mode::Apply),
                revoke_mode: Mutex::new(Mode::Apply),
                organizers_ok: Mutex::new(true),
                in_flight: AtomicUsize::new(0),
                mutations: AtomicUsize::new(0),
                pause: std::time::Duration::ZERO,
                folder_drive: Mutex::new(DRIVE.into()),
                folder_limited: Mutex::new(true),
                grant_calls: AtomicUsize::new(0),
                list_calls: AtomicUsize::new(0),
                inject_before_list: Mutex::new(None),
                unlimit_after_list: Mutex::new(None),
                unlimit_after_grant: Mutex::new(None),
                foreign_organizer_after_revoke: Mutex::new(None),
                revoke_calls: AtomicUsize::new(0),
            }
        }

        fn direct(&self) -> Vec<DirectPermission> {
            self.perms.lock().unwrap().clone()
        }

        fn add(&self, permission: DirectPermission) {
            self.perms.lock().unwrap().push(permission);
        }

        fn member_writers(&self) -> BTreeSet<String> {
            self.direct()
                .into_iter()
                .filter(|p| p.kind == "user" && p.role == "writer")
                .filter_map(|p| p.email)
                .collect()
        }

        async fn mutate<T>(&self, f: impl FnOnce() -> T) -> T {
            assert_eq!(
                self.in_flight.fetch_add(1, Ordering::SeqCst),
                0,
                "overlapping ACL mutations"
            );
            if !self.pause.is_zero() {
                tokio::time::sleep(self.pause).await;
            }
            self.mutations.fetch_add(1, Ordering::SeqCst);
            let result = f();
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        }
    }

    fn perm(id: &str, kind: &str, role: &str, email: Option<&str>) -> DirectPermission {
        DirectPermission {
            id: id.into(),
            kind: kind.into(),
            role: role.into(),
            email: email.map(String::from),
        }
    }

    fn unresolved() -> DriveProvisionError {
        DriveProvisionError::Unresolved {
            safe_message: "lost".into(),
        }
    }

    impl DriveStorageProvisioner for AclModel {
        fn account<'a>(&'a self, _t: &'a str) -> ProvisionFuture<'a, DriveAccount> {
            let email = self.account_email.lock().unwrap().clone();
            Box::pin(async move {
                Ok(DriveAccount {
                    email,
                    can_create_drives: true,
                })
            })
        }
        fn get_shared_drive<'a>(
            &'a self,
            _t: &'a str,
            _d: &'a str,
        ) -> ProvisionFuture<'a, Option<SharedDriveFacts>> {
            unreachable!("not used by reconciliation")
        }
        fn find_shared_drives_by_name<'a>(
            &'a self,
            _t: &'a str,
            _n: &'a str,
        ) -> ProvisionFuture<'a, Vec<SharedDriveFacts>> {
            unreachable!("not used by reconciliation")
        }
        fn create_shared_drive<'a>(
            &'a self,
            _t: &'a str,
            _n: &'a str,
            _r: &'a str,
        ) -> ProvisionFuture<'a, SharedDriveFacts> {
            unreachable!("not used by reconciliation")
        }
        fn create_folder<'a>(
            &'a self,
            _t: &'a str,
            _d: &'a str,
            _n: &'a str,
        ) -> ProvisionFuture<'a, String> {
            unreachable!("not used by reconciliation")
        }
        fn verify_shared_drive_organizers<'a>(
            &'a self,
            _t: &'a str,
            _d: &'a str,
            _o: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            let ok = *self.organizers_ok.lock().unwrap();
            Box::pin(async move {
                if ok {
                    Ok(())
                } else {
                    Err(DriveProvisionError::Provider {
                        safe_message:
                            "Shared Drive contains an organizer outside the Product owner identity."
                                .into(),
                    })
                }
            })
        }
        fn limit_folder_access<'a>(&'a self, _t: &'a str, _f: &'a str) -> ProvisionFuture<'a, ()> {
            unreachable!("not used by reconciliation")
        }
        fn verify_limited_folder<'a>(
            &'a self,
            _t: &'a str,
            _f: &'a str,
            _o: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            unreachable!("not used by reconciliation")
        }
        fn grant_member_access<'a>(
            &'a self,
            _t: &'a str,
            _f: &'a str,
            member_email: &'a str,
        ) -> ProvisionFuture<'a, String> {
            let call = self.grant_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let unlimit = *self.unlimit_after_grant.lock().unwrap() == Some(call);
                self.mutate(|| {
                    let mode = *self.grant_mode.lock().unwrap();
                    let id = format!("perm-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
                    match mode {
                        Mode::Refuse => return Err(DriveProvisionError::Refused),
                        Mode::LostUnresolved => return Err(unresolved()),
                        Mode::AckNoEffect => return Ok(id),
                        Mode::Apply | Mode::ApplyUnresolved => {
                            self.add(perm(&id, "user", "writer", Some(member_email)));
                            if unlimit {
                                *self.folder_limited.lock().unwrap() = false;
                            }
                        }
                    }
                    if mode == Mode::ApplyUnresolved {
                        Err(unresolved())
                    } else {
                        Ok(id)
                    }
                })
                .await
            })
        }
        fn list_direct_permissions<'a>(
            &'a self,
            _t: &'a str,
            _f: &'a str,
        ) -> ProvisionFuture<'a, Vec<DirectPermission>> {
            let call = self.list_calls.fetch_add(1, Ordering::SeqCst);
            let inject = self.inject_before_list.lock().unwrap().clone();
            if let Some((at, permission)) = inject {
                if at == call {
                    self.add(permission);
                }
            }
            let perms = self.direct();
            if *self.unlimit_after_list.lock().unwrap() == Some(call) {
                *self.folder_limited.lock().unwrap() = false;
            }
            Box::pin(async move { Ok(perms) })
        }
        fn confirm_ledger_folder<'a>(
            &'a self,
            _t: &'a str,
            folder_id: &'a str,
            drive_id: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            let ok = folder_id == FOLDER
                && *self.folder_drive.lock().unwrap() == drive_id
                && *self.folder_limited.lock().unwrap();
            Box::pin(async move {
                if ok {
                    Ok(())
                } else {
                    Err(DriveProvisionError::Provider {
                        safe_message:
                            "Google Drive did not confirm the bound limited ledger folder.".into(),
                    })
                }
            })
        }
        fn revoke_member_access<'a>(
            &'a self,
            _t: &'a str,
            _f: &'a str,
            permission_id: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            let call = self.revoke_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let foreign = *self.foreign_organizer_after_revoke.lock().unwrap() == Some(call);
                self.mutate(|| {
                    let mode = *self.revoke_mode.lock().unwrap();
                    match mode {
                        Mode::Refuse => return Err(DriveProvisionError::Refused),
                        Mode::LostUnresolved => return Err(unresolved()),
                        Mode::AckNoEffect => return Ok(()),
                        Mode::Apply | Mode::ApplyUnresolved => {
                            self.perms.lock().unwrap().retain(|p| p.id != permission_id);
                            if foreign {
                                *self.organizers_ok.lock().unwrap() = false;
                            }
                        }
                    }
                    if mode == Mode::ApplyUnresolved {
                        Err(unresolved())
                    } else {
                        Ok(())
                    }
                })
                .await
            })
        }
    }

    fn member(member_ref: &str, email: &str) -> DesiredMember {
        DesiredMember {
            member_ref: member_ref.into(),
            google_account: email.into(),
        }
    }

    async fn reconcile(
        model: &AclModel,
        secrets: &dyn SecretsStore,
        desired: &[DesiredMember],
    ) -> Result<AclReconcileReport, AclReconcileError> {
        let lock = tokio::sync::Mutex::new(());
        let guard = lock.lock().await;
        reconcile_member_acl(&guard, model, secrets, "token", &binding(), desired).await
    }

    fn binding() -> LedgerFolderBinding {
        LedgerFolderBinding::for_tests(FOLDER, DRIVE, OWNER)
    }

    #[tokio::test]
    async fn grants_exactly_the_desired_members_and_verifies() {
        let model = AclModel::new();
        let secrets = InMemorySecretsStore::new();
        let report = reconcile(
            &model,
            &secrets,
            &[
                member("m-1", "Alice@Example.com"),
                member("m-2", "bob@example.com"),
            ],
        )
        .await
        .unwrap();
        assert!(report.verified, "{report:?}");
        assert_eq!(report.granted.len(), 2);
        assert_eq!(
            model.member_writers(),
            BTreeSet::from([
                "alice@example.com".to_string(),
                "bob@example.com".to_string()
            ])
        );
        let journal = recorded_folder_acl(&secrets, FOLDER).unwrap().unwrap();
        assert!(journal
            .members
            .values()
            .all(|b| matches!(b.state, MemberAclState::Granted { .. })));

        // Idempotent: a second run changes nothing.
        let before = model.mutations.load(Ordering::SeqCst);
        let again = reconcile(
            &model,
            &secrets,
            &[
                member("m-1", "alice@example.com"),
                member("m-2", "bob@example.com"),
            ],
        )
        .await
        .unwrap();
        assert!(again.verified);
        assert_eq!(model.mutations.load(Ordering::SeqCst), before);
    }

    #[tokio::test]
    async fn revoked_member_loses_access_and_absence_is_verified() {
        let model = AclModel::new();
        let secrets = InMemorySecretsStore::new();
        reconcile(
            &model,
            &secrets,
            &[
                member("m-1", "alice@example.com"),
                member("m-2", "bob@example.com"),
            ],
        )
        .await
        .unwrap();
        let report = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(report.verified, "{report:?}");
        assert_eq!(report.revoked.len(), 1);
        assert_eq!(
            model.member_writers(),
            BTreeSet::from(["alice@example.com".to_string()])
        );
        let journal = recorded_folder_acl(&secrets, FOLDER).unwrap().unwrap();
        assert!(!journal.members.contains_key("m-2"));
        assert!(journal.pending_revocations.is_empty());
    }

    #[tokio::test]
    async fn acl_drift_is_revoked_including_nonmembers_domains_and_wrong_roles() {
        let model = AclModel::new();
        model.add(perm("drift-domain", "domain", "writer", None));
        model.add(perm("drift-anyone", "anyone", "reader", None));
        model.add(perm(
            "drift-nonmember",
            "user",
            "writer",
            Some("mallory@example.com"),
        ));
        model.add(perm(
            "drift-group",
            "group",
            "reader",
            Some("team@example.com"),
        ));
        model.add(perm(
            "drift-role",
            "user",
            "owner",
            Some("alice@example.com"),
        ));
        let secrets = InMemorySecretsStore::new();
        let report = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(report.verified, "{report:?}");
        let ids: BTreeSet<String> = model.direct().into_iter().map(|p| p.id).collect();
        assert!(ids.contains("owner-perm"));
        for drift in [
            "drift-domain",
            "drift-anyone",
            "drift-nonmember",
            "drift-group",
            "drift-role",
        ] {
            assert!(!ids.contains(drift), "{drift} must be revoked");
        }
        assert_eq!(
            model.member_writers(),
            BTreeSet::from(["alice@example.com".to_string()])
        );
    }

    #[tokio::test]
    async fn ambiguous_grant_is_unresolved_then_adopted_without_duplicate() {
        let model = AclModel::new();
        *model.grant_mode.lock().unwrap() = Mode::ApplyUnresolved;
        let secrets = InMemorySecretsStore::new();
        let first = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(!first.verified);
        assert_eq!(first.unresolved, vec!["grant:m-1".to_string()]);
        assert_eq!(
            recorded_folder_acl(&secrets, FOLDER)
                .unwrap()
                .unwrap()
                .members["m-1"]
                .state,
            MemberAclState::GrantPending
        );

        *model.grant_mode.lock().unwrap() = Mode::Apply;
        let second = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(second.verified, "{second:?}");
        assert_eq!(second.adopted, vec!["m-1".to_string()]);
        assert!(second.granted.is_empty(), "no second grant is sent");
        let writers: Vec<_> = model
            .direct()
            .into_iter()
            .filter(|p| p.role == "writer")
            .collect();
        assert_eq!(writers.len(), 1);
    }

    #[tokio::test]
    async fn unresolved_grant_stops_every_later_grant_in_the_run() {
        let model = AclModel::new();
        *model.grant_mode.lock().unwrap() = Mode::ApplyUnresolved;
        let secrets = InMemorySecretsStore::new();
        let members = [
            member("m-1", "alice@example.com"),
            member("m-2", "bob@example.com"),
            member("m-3", "carol@example.com"),
        ];
        let first = reconcile(&model, &secrets, &members).await.unwrap();
        assert!(!first.verified);
        assert!(first.grants_withheld);
        assert_eq!(first.unresolved.len(), 1, "{first:?}");
        assert_eq!(
            model.grant_calls.load(Ordering::SeqCst),
            1,
            "no grant is sent while an earlier one may still be in flight"
        );
        let journal = recorded_folder_acl(&secrets, FOLDER).unwrap().unwrap();
        assert_eq!(
            journal.members.len(),
            1,
            "only the in-flight intent is recorded"
        );
        assert!(journal
            .members
            .values()
            .all(|binding| binding.state == MemberAclState::GrantPending));

        // The next run resolves the ambiguous grant by observation first,
        // then grants the rest once each.
        *model.grant_mode.lock().unwrap() = Mode::Apply;
        let second = reconcile(&model, &secrets, &members).await.unwrap();
        assert!(second.verified, "{second:?}");
        assert_eq!(second.adopted.len(), 1);
        assert_eq!(second.granted.len(), 2);
        assert_eq!(model.member_writers().len(), 3);
    }

    #[tokio::test]
    async fn lost_grant_that_did_not_apply_is_granted_once_on_retry() {
        let model = AclModel::new();
        *model.grant_mode.lock().unwrap() = Mode::LostUnresolved;
        let secrets = InMemorySecretsStore::new();
        let first = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(!first.verified);
        *model.grant_mode.lock().unwrap() = Mode::Apply;
        let second = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(second.verified);
        assert_eq!(second.granted, vec!["m-1".to_string()]);
        assert_eq!(model.member_writers().len(), 1);
    }

    #[tokio::test]
    async fn restart_during_incomplete_provisioning_resolves_pending_intents() {
        // A previous process recorded intents and crashed before recording
        // results: one grant took effect, one did not, and one revocation
        // was sent but is unconfirmed (still present).
        let model = AclModel::new();
        model.add(perm(
            "applied-before-crash",
            "user",
            "writer",
            Some("alice@example.com"),
        ));
        model.add(perm(
            "revoke-before-crash",
            "user",
            "writer",
            Some("mallory@example.com"),
        ));
        let secrets = InMemorySecretsStore::new();
        let mut journal = FolderAclJournal {
            owner_google_account: OWNER.into(),
            drive_id: DRIVE.into(),
            ..Default::default()
        };
        for (member_ref, email) in [("m-1", "alice@example.com"), ("m-2", "bob@example.com")] {
            journal.members.insert(
                member_ref.into(),
                MemberAclBinding {
                    google_account: email.into(),
                    state: MemberAclState::GrantPending,
                },
            );
        }
        journal
            .pending_revocations
            .insert("revoke-before-crash".into());
        store_journal(&secrets, FOLDER, &journal).unwrap();

        let report = reconcile(
            &model,
            &secrets,
            &[
                member("m-1", "alice@example.com"),
                member("m-2", "bob@example.com"),
            ],
        )
        .await
        .unwrap();
        assert!(report.verified, "{report:?}");
        assert_eq!(report.adopted, vec!["m-1".to_string()]);
        assert_eq!(report.granted, vec!["m-2".to_string()]);
        assert_eq!(report.revoked, vec!["revoke-before-crash".to_string()]);
        assert_eq!(
            model.member_writers(),
            BTreeSet::from([
                "alice@example.com".to_string(),
                "bob@example.com".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn ambiguous_revocation_keeps_the_intent_until_absence_is_observed() {
        let model = AclModel::new();
        let secrets = InMemorySecretsStore::new();
        reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        *model.revoke_mode.lock().unwrap() = Mode::LostUnresolved;
        let first = reconcile(&model, &secrets, &[]).await.unwrap();
        assert!(!first.verified);
        assert_eq!(
            recorded_folder_acl(&secrets, FOLDER)
                .unwrap()
                .unwrap()
                .pending_revocations
                .len(),
            1
        );
        assert_eq!(model.member_writers().len(), 1, "access still present");

        *model.revoke_mode.lock().unwrap() = Mode::Apply;
        let second = reconcile(&model, &secrets, &[]).await.unwrap();
        assert!(second.verified, "{second:?}");
        assert!(model.member_writers().is_empty());
    }

    #[tokio::test]
    async fn refused_grant_is_reported_and_not_left_pending() {
        let model = AclModel::new();
        *model.grant_mode.lock().unwrap() = Mode::Refuse;
        let secrets = InMemorySecretsStore::new();
        let report = reconcile(&model, &secrets, &[member("m-1", "alice@example.com")])
            .await
            .unwrap();
        assert!(!report.verified);
        assert_eq!(report.refused, vec!["grant:m-1".to_string()]);
        assert!(recorded_folder_acl(&secrets, FOLDER)
            .unwrap()
            .unwrap()
            .members
            .is_empty());
    }

    #[tokio::test]
    async fn replaced_credential_or_foreign_organizer_changes_nothing() {
        let secrets = InMemorySecretsStore::new();
        let replaced = AclModel::new();
        *replaced.account_email.lock().unwrap() = "attacker@example.com".into();
        replaced.add(perm("drift", "domain", "writer", None));
        assert_eq!(
            reconcile(&replaced, &secrets, &[member("m-1", "alice@example.com")]).await,
            Err(AclReconcileError::IdentityMismatch)
        );
        assert_eq!(replaced.mutations.load(Ordering::SeqCst), 0);

        let organizer = AclModel::new();
        *organizer.organizers_ok.lock().unwrap() = false;
        assert!(matches!(
            reconcile(&organizer, &secrets, &[member("m-1", "alice@example.com")]).await,
            Err(AclReconcileError::OrganizerAuditFailed(_))
        ));
        assert_eq!(organizer.mutations.load(Ordering::SeqCst), 0);
        assert!(recorded_folder_acl(&secrets, FOLDER).unwrap().is_none());
    }

    #[tokio::test]
    async fn journal_owned_by_another_identity_is_refused() {
        let secrets = InMemorySecretsStore::new();
        store_journal(
            &secrets,
            FOLDER,
            &FolderAclJournal {
                owner_google_account: "previous-owner@example.com".into(),
                drive_id: DRIVE.into(),
                ..Default::default()
            },
        )
        .unwrap();
        let model = AclModel::new();
        assert_eq!(
            reconcile(&model, &secrets, &[member("m-1", "alice@example.com")]).await,
            Err(AclReconcileError::IdentityMismatch)
        );
        assert_eq!(model.mutations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_desired_sets_change_nothing() {
        for desired in [
            vec![member("m-1", "not-an-email")],
            vec![member("m-1", "a@b@example.com")],
            vec![member("", "alice@example.com")],
            vec![member("m-1", OWNER)],
            vec![
                member("m-1", "alice@example.com"),
                member("m-2", "ALICE@example.com"),
            ],
            vec![
                member("m-1", "alice@example.com"),
                member("m-1", "bob@example.com"),
            ],
        ] {
            let model = AclModel::new();
            let secrets = InMemorySecretsStore::new();
            assert!(matches!(
                reconcile(&model, &secrets, &desired).await,
                Err(AclReconcileError::InvalidDesiredSet(_))
            ));
            assert_eq!(model.mutations.load(Ordering::SeqCst), 0);
        }
    }

    /// Store whose writes all fail after `ok_writes` successes.
    struct FailingAfter {
        inner: InMemorySecretsStore,
        ok_writes: usize,
        writes: AtomicUsize,
    }

    impl SecretsStore for FailingAfter {
        fn read_secret_checked(
            &self,
            s: &str,
            k: &str,
        ) -> Result<Option<String>, bicameral_config::SecretReadError> {
            self.inner.read_secret_checked(s, k)
        }
        fn write_secret(&self, s: &str, k: &str, v: &str) -> anyhow::Result<()> {
            if self.writes.fetch_add(1, Ordering::SeqCst) >= self.ok_writes {
                anyhow::bail!("injected journal write failure");
            }
            self.inner.write_secret(s, k, v)
        }
        fn delete_secret(&self, s: &str, k: &str) -> anyhow::Result<()> {
            self.inner.delete_secret(s, k)
        }
    }

    #[tokio::test]
    async fn unrecorded_intent_sends_no_provider_mutation() {
        // Write 0 (the initial journal) succeeds; write 1 (the grant intent)
        // fails, so no grant may be sent.
        let model = AclModel::new();
        let secrets = FailingAfter {
            inner: InMemorySecretsStore::new(),
            ok_writes: 1,
            writes: AtomicUsize::new(0),
        };
        assert!(matches!(
            reconcile(&model, &secrets, &[member("m-1", "alice@example.com")]).await,
            Err(AclReconcileError::Journal(_))
        ));
        assert_eq!(model.mutations.load(Ordering::SeqCst), 0);
        assert!(model.member_writers().is_empty());
    }

    #[tokio::test]
    async fn malformed_journal_fails_closed() {
        for raw in [
            "not json",
            r#"{"ledger-folder-1":{"owner_google_account":"Owner@Example.com"}}"#,
            r#"{"ledger-folder-1":{"owner_google_account":"owner@example.com","members":{"m":{"google_account":"a@example.com","state":{"state":"granted","permission_id":" "}}}}}"#,
            r#"{"ledger-folder-1":{"owner_google_account":"owner@example.com","extra":1}}"#,
        ] {
            let secrets = InMemorySecretsStore::new();
            secrets
                .write_secret(
                    bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
                    DRIVE_MEMBER_ACL_JOURNAL_KEY,
                    raw,
                )
                .unwrap();
            let model = AclModel::new();
            assert!(
                matches!(
                    reconcile(&model, &secrets, &[member("m-1", "alice@example.com")]).await,
                    Err(AclReconcileError::Journal(_))
                ),
                "{raw}"
            );
            assert_eq!(model.mutations.load(Ordering::SeqCst), 0, "{raw}");
        }
    }

    #[tokio::test]
    async fn revocation_barrier_withholds_every_grant_until_removal_is_confirmed() {
        // A drift permission must be removed before bob is granted. Each
        // revocation outcome other than confirmed removal blocks all grants.
        for mode in [
            Mode::Refuse,
            Mode::LostUnresolved,
            Mode::ApplyUnresolved,
            Mode::AckNoEffect,
        ] {
            let model = AclModel::new();
            model.add(perm("drift", "user", "writer", Some("mallory@example.com")));
            *model.revoke_mode.lock().unwrap() = mode;
            let secrets = InMemorySecretsStore::new();
            let report = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
                .await
                .unwrap();
            assert!(report.grants_withheld, "{report:?}");
            assert!(!report.verified);
            assert_eq!(
                model.grant_calls.load(Ordering::SeqCst),
                0,
                "no grant call while removal is unconfirmed"
            );
            let journal = recorded_folder_acl(&secrets, FOLDER).unwrap().unwrap();
            if mode != Mode::ApplyUnresolved {
                assert!(
                    journal.pending_revocations.contains("drift"),
                    "intent is kept for retry"
                );
            }

            // Once removal is confirmed, the next run grants.
            *model.revoke_mode.lock().unwrap() = Mode::Apply;
            let retry = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
                .await
                .unwrap();
            assert!(retry.verified, "{retry:?}");
            assert_eq!(
                model.member_writers(),
                BTreeSet::from(["bob@example.com".to_string()])
            );
        }
    }

    #[tokio::test]
    async fn scope_lost_mid_run_blocks_grants_or_verification() {
        // Lifted right after the first enumeration: the pre-grant scope
        // check refuses before any grant.
        let model = AclModel::new();
        *model.unlimit_after_list.lock().unwrap() = Some(0);
        let secrets = InMemorySecretsStore::new();
        let outcome = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")]).await;
        assert!(
            matches!(outcome, Err(AclReconcileError::FolderScope(_)))
                || outcome.as_ref().is_ok_and(|report| !report.verified),
            "{outcome:?}"
        );
        assert_eq!(model.grant_calls.load(Ordering::SeqCst), 0);

        // Lifted right after the final verification's enumeration: grants
        // happened, but the post-enumeration scope check fails verification.
        let model = AclModel::new();
        let secrets = InMemorySecretsStore::new();
        let calls_before_verify = {
            let probe = AclModel::new();
            let probe_secrets = InMemorySecretsStore::new();
            reconcile(&probe, &probe_secrets, &[member("m-1", "bob@example.com")])
                .await
                .unwrap();
            probe.list_calls.load(Ordering::SeqCst)
        };
        *model.unlimit_after_list.lock().unwrap() = Some(calls_before_verify - 1);
        let report = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
            .await
            .unwrap();
        assert_eq!(model.grant_calls.load(Ordering::SeqCst), 1);
        assert!(!report.verified, "{report:?}");
    }

    #[tokio::test]
    async fn scope_lost_after_the_first_grant_stops_the_second() {
        let model = AclModel::new();
        *model.unlimit_after_grant.lock().unwrap() = Some(0);
        let secrets = InMemorySecretsStore::new();
        let outcome = reconcile(
            &model,
            &secrets,
            &[
                member("m-1", "alice@example.com"),
                member("m-2", "bob@example.com"),
            ],
        )
        .await;
        assert!(
            matches!(outcome, Err(AclReconcileError::FolderScope(_))),
            "{outcome:?}"
        );
        // Exactly one provider grant was sent; the second never was.
        assert_eq!(model.grant_calls.load(Ordering::SeqCst), 1);
        assert_eq!(model.mutations.load(Ordering::SeqCst), 1);
        assert_eq!(model.member_writers().len(), 1);
        // Journal: the sent grant is recorded as granted, the unsent one has
        // no pending intent.
        let journal = recorded_folder_acl(&secrets, FOLDER).unwrap().unwrap();
        let states: Vec<&MemberAclState> =
            journal.members.values().map(|entry| &entry.state).collect();
        assert_eq!(states.len(), 1, "{journal:?}");
        assert!(matches!(states[0], MemberAclState::Granted { .. }));
        assert!(journal.pending_revocations.is_empty());
    }

    #[tokio::test]
    async fn scope_lost_after_the_first_revocation_stops_the_second() {
        let model = AclModel::new();
        model.add(perm("ext-1", "user", "writer", Some("eve@example.com")));
        model.add(perm("ext-2", "domain", "reader", None));
        *model.foreign_organizer_after_revoke.lock().unwrap() = Some(0);
        let secrets = InMemorySecretsStore::new();
        let outcome = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")]).await;
        assert!(
            matches!(outcome, Err(AclReconcileError::OrganizerAuditFailed(_))),
            "{outcome:?}"
        );
        assert_eq!(model.revoke_calls.load(Ordering::SeqCst), 1);
        assert_eq!(model.mutations.load(Ordering::SeqCst), 1);
        assert_eq!(model.grant_calls.load(Ordering::SeqCst), 0);
        assert_eq!(model.direct().len(), 2);
    }

    #[tokio::test]
    async fn member_desired_again_while_its_revocation_is_pending_is_not_readopted() {
        let model = AclModel::new();
        let secrets = InMemorySecretsStore::new();
        let alice = member("m-1", "alice@example.com");
        let bob = member("m-2", "bob@example.com");
        let carol = member("m-3", "carol@example.com");
        assert!(
            reconcile(&model, &secrets, &[alice.clone(), bob.clone()])
                .await
                .unwrap()
                .verified
        );
        // Alice is removed, but the revocation outcome is unknown.
        *model.revoke_mode.lock().unwrap() = Mode::LostUnresolved;
        let removed = reconcile(&model, &secrets, &[bob.clone()]).await.unwrap();
        assert!(!removed.verified);
        let pending = recorded_folder_acl(&secrets, FOLDER)
            .unwrap()
            .unwrap()
            .pending_revocations;
        assert_eq!(pending.len(), 1);

        // Alice is desired again (and carol is new) while the revocation is
        // still unresolved: the pending permission is not re-adopted and no
        // grant is made.
        let grants_before = model.grant_calls.load(Ordering::SeqCst);
        let again = reconcile(
            &model,
            &secrets,
            &[alice.clone(), bob.clone(), carol.clone()],
        )
        .await
        .unwrap();
        assert!(again.grants_withheld, "{again:?}");
        assert!(!again.adopted.contains(&"m-1".to_string()));
        assert_eq!(model.grant_calls.load(Ordering::SeqCst), grants_before);

        // Once removal is confirmed: revoked, then re-granted cleanly.
        *model.revoke_mode.lock().unwrap() = Mode::Apply;
        let settled = reconcile(&model, &secrets, &[alice, bob, carol])
            .await
            .unwrap();
        assert!(settled.verified, "{settled:?}");
        assert!(recorded_folder_acl(&secrets, FOLDER)
            .unwrap()
            .unwrap()
            .pending_revocations
            .is_empty());
        assert_eq!(model.member_writers().len(), 3);
    }

    #[tokio::test]
    async fn drift_appearing_during_the_run_withholds_grants() {
        // The second enumeration (the barrier's fresh read) sees a new
        // external grant that the first one did not.
        let model = AclModel::new();
        *model.inject_before_list.lock().unwrap() =
            Some((1, perm("late", "domain", "reader", None)));
        let secrets = InMemorySecretsStore::new();
        let report = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
            .await
            .unwrap();
        assert!(report.grants_withheld, "{report:?}");
        assert_eq!(model.grant_calls.load(Ordering::SeqCst), 0);
        assert!(recorded_folder_acl(&secrets, FOLDER)
            .unwrap()
            .unwrap()
            .pending_revocations
            .contains("late"));
        // The next run revokes it and then grants.
        let retry = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
            .await
            .unwrap();
        assert!(retry.verified, "{retry:?}");
        assert!(!model.direct().iter().any(|p| p.id == "late"));
    }

    #[tokio::test]
    async fn drift_after_grants_fails_final_verification() {
        // Injected before the final enumeration (list calls: initial,
        // barrier, final).
        let model = AclModel::new();
        *model.inject_before_list.lock().unwrap() =
            Some((2, perm("final-drift", "anyone", "reader", None)));
        let secrets = InMemorySecretsStore::new();
        let report = reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
            .await
            .unwrap();
        assert!(!report.verified, "{report:?}");
    }

    #[tokio::test]
    async fn foreign_or_unlimited_folder_changes_nothing() {
        let secrets = InMemorySecretsStore::new();
        let foreign = AclModel::new();
        *foreign.folder_drive.lock().unwrap() = "another-drive".into();
        foreign.add(perm("drift", "domain", "writer", None));
        assert!(matches!(
            reconcile(&foreign, &secrets, &[member("m-1", "bob@example.com")]).await,
            Err(AclReconcileError::FolderScope(_))
        ));
        assert_eq!(foreign.mutations.load(Ordering::SeqCst), 0);

        let unlimited = AclModel::new();
        *unlimited.folder_limited.lock().unwrap() = false;
        assert!(matches!(
            reconcile(&unlimited, &secrets, &[member("m-1", "bob@example.com")]).await,
            Err(AclReconcileError::FolderScope(_))
        ));
        assert_eq!(unlimited.mutations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn inheritance_reenabled_after_grants_fails_verification() {
        // Granting succeeds, then the folder stops being limited before the
        // final check: direct-set equality alone must not report verified.
        let model = AclModel::new();
        let secrets = InMemorySecretsStore::new();
        reconcile(&model, &secrets, &[member("m-1", "bob@example.com")])
            .await
            .unwrap();
        *model.folder_limited.lock().unwrap() = false;
        assert!(matches!(
            reconcile(&model, &secrets, &[member("m-1", "bob@example.com")]).await,
            Err(AclReconcileError::FolderScope(_))
        ));
    }

    #[tokio::test]
    async fn journal_bound_to_another_drive_is_refused() {
        let secrets = InMemorySecretsStore::new();
        store_journal(
            &secrets,
            FOLDER,
            &FolderAclJournal {
                owner_google_account: OWNER.into(),
                drive_id: "another-drive".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let model = AclModel::new();
        assert_eq!(
            reconcile(&model, &secrets, &[member("m-1", "bob@example.com")]).await,
            Err(AclReconcileError::IdentityMismatch)
        );
        assert_eq!(model.mutations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn journal_with_duplicate_bindings_fails_closed() {
        for raw in [
            r#"{"ledger-folder-1":{"owner_google_account":"owner@example.com","drive_id":"drive-1","members":{"a":{"google_account":"x@example.com","state":{"state":"grant_pending"}},"b":{"google_account":"x@example.com","state":{"state":"grant_pending"}}}}}"#,
            r#"{"ledger-folder-1":{"owner_google_account":"owner@example.com","drive_id":"drive-1","members":{"a":{"google_account":"x@example.com","state":{"state":"granted","permission_id":"p"}},"b":{"google_account":"y@example.com","state":{"state":"granted","permission_id":"p"}}}}}"#,
            r#"{"ledger-folder-1":{"owner_google_account":"owner@example.com"}}"#,
        ] {
            let secrets = InMemorySecretsStore::new();
            secrets
                .write_secret(
                    bicameral_config::connections::connection_keys::GOOGLE_SOURCE_ID,
                    DRIVE_MEMBER_ACL_JOURNAL_KEY,
                    raw,
                )
                .unwrap();
            let model = AclModel::new();
            assert!(
                matches!(
                    reconcile(&model, &secrets, &[]).await,
                    Err(AclReconcileError::Journal(_))
                ),
                "{raw}"
            );
            assert_eq!(model.mutations.load(Ordering::SeqCst), 0);
        }
    }

    /// Store whose checked reads always fail (locked keyring).
    struct LockedStore;
    impl SecretsStore for LockedStore {
        fn read_secret_checked(
            &self,
            _s: &str,
            _k: &str,
        ) -> Result<Option<String>, bicameral_config::SecretReadError> {
            Err(bicameral_config::SecretReadError {
                message: "locked".into(),
            })
        }
        fn write_secret(&self, _s: &str, _k: &str, _v: &str) -> anyhow::Result<()> {
            panic!("no write may follow an unreadable journal")
        }
        fn delete_secret(&self, _s: &str, _k: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn inaccessible_journal_is_not_treated_as_empty() {
        let model = AclModel::new();
        model.add(perm("drift", "domain", "writer", None));
        assert!(matches!(
            reconcile(&model, &LockedStore, &[member("m-1", "bob@example.com")]).await,
            Err(AclReconcileError::Journal(_))
        ));
        assert_eq!(model.mutations.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn journals_for_other_folders_are_retained() {
        let secrets = InMemorySecretsStore::new();
        let journal = |drive: &str| FolderAclJournal {
            owner_google_account: OWNER.into(),
            drive_id: drive.into(),
            ..Default::default()
        };
        store_journal(&secrets, "folder-a", &journal("drive-a")).unwrap();
        store_journal(&secrets, "folder-b", &journal("drive-b")).unwrap();
        assert_eq!(
            recorded_folder_acl(&secrets, "folder-a").unwrap(),
            Some(journal("drive-a"))
        );
        assert_eq!(
            recorded_folder_acl(&secrets, "folder-b").unwrap(),
            Some(journal("drive-b"))
        );
    }

    #[test]
    fn binding_comes_only_from_a_provisioned_ledger_with_a_drive() {
        let descriptor =
            |drive: Option<&str>| bicameral_api::provider_resource::ProviderResourceDescriptor {
                provider: "google".into(),
                resource_kind: "drive_folder".into(),
                folder_id: FOLDER.into(),
                folder_display_name: "Bicameral".into(),
                drive_id: drive.map(String::from),
                mime_type: crate::google_resource_selection::DRIVE_FOLDER_MIME_TYPE.into(),
                can_add_children: true,
                can_list_children: Some(true),
            };
        let ledger = |drive: Option<&str>, owner: &str| {
            crate::google_drive_provisioning::ProvisionedLedger {
                descriptor: descriptor(drive),
                owner_google_account: owner.into(),
            }
        };
        assert_eq!(
            LedgerFolderBinding::from_provisioned(&ledger(Some(DRIVE), "Owner@Example.com")),
            Some(binding())
        );
        assert_eq!(
            LedgerFolderBinding::from_provisioned(&ledger(None, OWNER)),
            None
        );
        assert_eq!(
            LedgerFolderBinding::from_provisioned(&ledger(Some(DRIVE), "not-an-email")),
            None
        );
    }

    #[tokio::test]
    async fn concurrent_grant_and_revocation_are_serialized_by_the_lock() {
        let mut model = AclModel::new();
        model.pause = std::time::Duration::from_millis(15);
        let model = std::sync::Arc::new(model);
        let secrets = std::sync::Arc::new(InMemorySecretsStore::new());
        let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        // Seed: alice is a member.
        {
            let guard = lock.lock().await;
            reconcile_member_acl(
                &guard,
                model.as_ref(),
                secrets.as_ref(),
                "token",
                &binding(),
                &[member("m-1", "alice@example.com")],
            )
            .await
            .unwrap();
        }
        // Concurrently: one run revokes alice, another grants bob too.
        let runs = [
            vec![],
            vec![
                member("m-1", "alice@example.com"),
                member("m-2", "bob@example.com"),
            ],
        ]
        .into_iter()
        .map(|desired| {
            let (model, secrets, lock) = (model.clone(), secrets.clone(), lock.clone());
            tokio::spawn(async move {
                let guard = lock.lock().await;
                let report = reconcile_member_acl(
                    &guard,
                    model.as_ref(),
                    secrets.as_ref(),
                    "token",
                    &binding(),
                    &desired,
                )
                .await
                .unwrap();
                (desired.len(), report)
            })
        })
        .collect::<Vec<_>>();
        let mut results = Vec::new();
        for run in runs {
            results.push(run.await.unwrap());
        }
        assert!(results.iter().all(|(_, report)| report.verified));
        // The provider and the journal agree with whichever run finished
        // last; there is no interleaved or partial state.
        let writers = model.member_writers();
        let journal = recorded_folder_acl(secrets.as_ref(), FOLDER)
            .unwrap()
            .unwrap();
        let journal_accounts: BTreeSet<String> = journal
            .members
            .values()
            .map(|binding| binding.google_account.clone())
            .collect();
        assert_eq!(writers, journal_accounts);
        assert!(
            writers.is_empty()
                || writers
                    == BTreeSet::from([
                        "alice@example.com".to_string(),
                        "bob@example.com".to_string()
                    ])
        );
    }
}
