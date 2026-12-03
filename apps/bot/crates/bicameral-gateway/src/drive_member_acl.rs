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
//! - Serialized: the caller must hold the daemon's Drive ACL lock (the
//!   provisioning lock) for the whole run; the guard is a parameter.
//! - Identity-bound: the connected Google account must be the folder's
//!   recorded owner, and the Shared Drive must have no other organizer,
//!   before any mutation.
//! - Revoke before grant, so a run never widens access while it narrows it.
//! - Write-ahead: every intended mutation is durably recorded (and read
//!   back) before the provider call; an unrecorded intent sends nothing.
//! - Crash and ambiguity safe: a pending intent is resolved on the next run
//!   by observing the folder ACL, never by assuming success or failure, so
//!   a retry neither duplicates a grant nor forgets an applied one.
//! - Verified: success requires a fresh full enumeration whose direct
//!   permissions are exactly the owner plus one writer per desired member,
//!   matching the recorded permission ids, and a clean organizer audit.
//!   Provider-side propagation of a revocation is not measured here.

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
    /// Member bindings keyed by canonical membership reference.
    #[serde(default)]
    pub members: BTreeMap<String, MemberAclBinding>,
    /// Direct permission ids whose removal was intended but not confirmed.
    #[serde(default)]
    pub pending_revocations: BTreeSet<String>,
}

/// Why a reconciliation could not run at all. No provider permission was
/// changed when one of these is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclReconcileError {
    /// The desired set is malformed (invalid identity, the owner listed as
    /// a member, or two members sharing one Google identity).
    InvalidDesiredSet(String),
    /// The connected Google account is not the folder's recorded owner.
    IdentityMismatch,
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
    /// True only when the final enumeration matched the desired set
    /// exactly and the organizer audit passed.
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
            && journal
                .pending_revocations
                .iter()
                .all(|id| !id.trim().is_empty());
        if !well_formed {
            return Err(journal_error(
                "The recorded Drive member-access journal is inconsistent.",
            ));
        }
    }
    Ok(journals)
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

/// Reconcile `folder_id`'s direct permissions to exactly the owner plus one
/// writer grant per desired member. See the module documentation for the
/// guarantees and the authority boundary.
///
/// `_serialized` must be a guard of the daemon's Drive ACL lock
/// (`AppState::drive_provisioning_lock`), held for the whole run.
#[allow(clippy::too_many_arguments)]
pub async fn reconcile_member_acl(
    _serialized: &tokio::sync::MutexGuard<'_, ()>,
    provisioner: &dyn DriveStorageProvisioner,
    secrets: &dyn bicameral_config::SecretsStore,
    access_token: &str,
    drive_id: &str,
    folder_id: &str,
    owner_google_account: &str,
    desired: &[DesiredMember],
) -> Result<AclReconcileReport, AclReconcileError> {
    let owner =
        validated_member_email(owner_google_account).ok_or(AclReconcileError::IdentityMismatch)?;
    let desired = desired_by_email(&owner, desired)?;

    // Identity binding: the credential in use must be the folder owner's.
    let account = provisioner
        .account(access_token)
        .await
        .map_err(|error| AclReconcileError::Provider(provider_message(&error)))?;
    if validated_member_email(&account.email).as_deref() != Some(owner.as_str()) {
        return Err(AclReconcileError::IdentityMismatch);
    }
    // A foreign organizer can read limited folders regardless of the ACL;
    // member scoping is not achievable, so nothing is changed.
    provisioner
        .verify_shared_drive_organizers(access_token, drive_id, &owner)
        .await
        .map_err(|error| AclReconcileError::OrganizerAuditFailed(provider_message(&error)))?;

    let mut journal = match load_journal(secrets, folder_id)? {
        Some(journal) if journal.owner_google_account != owner => {
            return Err(AclReconcileError::IdentityMismatch)
        }
        Some(journal) => journal,
        None => FolderAclJournal {
            owner_google_account: owner.clone(),
            ..Default::default()
        },
    };
    let mut report = AclReconcileReport::default();

    let observed = provisioner
        .list_direct_permissions(access_token, folder_id)
        .await
        .map_err(|error| AclReconcileError::Provider(provider_message(&error)))?;
    let observed_ids: BTreeSet<&str> = observed.iter().map(|p| p.id.as_str()).collect();

    // 1. Resolve recorded state against what the provider shows now.
    for (member_ref, binding) in journal.members.clone() {
        let observed_writer = observed
            .iter()
            .find(|p| is_member_writer(p, &binding.google_account));
        match (&binding.state, observed_writer) {
            // A grant whose outcome was unknown (crash or ambiguous answer)
            // took effect: adopt the observed id rather than granting again.
            (MemberAclState::GrantPending, Some(permission)) => {
                journal.members.insert(
                    member_ref.clone(),
                    MemberAclBinding {
                        google_account: binding.google_account.clone(),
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

    // 2. Revoke every direct permission that is neither the owner nor the
    // one writer grant kept per desired member. Revocation runs first.
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    for permission in &observed {
        if is_owner(permission, &owner) {
            continue;
        }
        if let Some(email) = permission.email.as_deref() {
            if desired.contains_key(email)
                && is_member_writer(permission, email)
                && !kept.contains_key(email)
            {
                // Prefer the recorded id when several grants exist.
                let recorded = journal.members.values().any(|binding| {
                    binding.google_account == email
                        && binding.state
                            == MemberAclState::Granted {
                                permission_id: permission.id.clone(),
                            }
                });
                let others_recorded = observed.iter().any(|other| {
                    other.id != permission.id
                        && is_member_writer(other, email)
                        && journal.members.values().any(|binding| {
                            binding.state
                                == MemberAclState::Granted {
                                    permission_id: other.id.clone(),
                                }
                        })
                });
                if recorded || !others_recorded {
                    kept.insert(email.to_string(), permission.id.clone());
                    continue;
                }
            }
        }
        journal.pending_revocations.insert(permission.id.clone());
        store_journal(secrets, folder_id, &journal)?;
        match provisioner
            .revoke_member_access(access_token, folder_id, &permission.id)
            .await
        {
            Ok(()) => {
                journal.pending_revocations.remove(&permission.id);
                journal.members.retain(|_, binding| {
                    binding.state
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

    // 3. Grant each desired member that has no kept writer grant.
    for (email, member_ref) in &desired {
        if let Some(permission_id) = kept.get(email) {
            let binding = MemberAclBinding {
                google_account: email.clone(),
                state: MemberAclState::Granted {
                    permission_id: permission_id.clone(),
                },
            };
            if journal.members.get(member_ref) != Some(&binding) {
                journal.members.insert(member_ref.clone(), binding);
                store_journal(secrets, folder_id, &journal)?;
                if !report.adopted.contains(member_ref) {
                    report.adopted.push(member_ref.clone());
                }
            }
            continue;
        }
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
            // Outcome unknown: keep the pending intent for the next run.
            Err(DriveProvisionError::Unresolved { .. })
            | Err(DriveProvisionError::Network { .. }) => {
                report.unresolved.push(format!("grant:{member_ref}"));
            }
            Err(_) => {
                journal.members.remove(member_ref);
                store_journal(secrets, folder_id, &journal)?;
                report.refused.push(format!("grant:{member_ref}"));
            }
        }
    }

    // 4. Verify effective direct access and the organizer boundary.
    report.verified = report.unresolved.is_empty()
        && report.refused.is_empty()
        && verify_exact_acl(
            provisioner,
            access_token,
            drive_id,
            folder_id,
            &owner,
            &journal,
        )
        .await;
    Ok(report)
}

/// True when the folder's direct permissions are exactly the owner plus
/// the recorded writer grant of every journaled member, and the Shared
/// Drive still has no foreign organizer.
async fn verify_exact_acl(
    provisioner: &dyn DriveStorageProvisioner,
    access_token: &str,
    drive_id: &str,
    folder_id: &str,
    owner: &str,
    journal: &FolderAclJournal,
) -> bool {
    let Ok(observed) = provisioner
        .list_direct_permissions(access_token, folder_id)
        .await
    else {
        return false;
    };
    let mut expected: BTreeMap<&str, &str> = BTreeMap::new();
    for binding in journal.members.values() {
        match &binding.state {
            MemberAclState::Granted { permission_id } => {
                expected.insert(permission_id.as_str(), binding.google_account.as_str());
            }
            MemberAclState::GrantPending => return false,
        }
    }
    if !journal.pending_revocations.is_empty() {
        return false;
    }
    let mut matched = BTreeSet::new();
    for permission in &observed {
        if is_owner(permission, owner) {
            continue;
        }
        match expected.get(permission.id.as_str()) {
            Some(email) if is_member_writer(permission, email) => {
                matched.insert(permission.id.as_str());
            }
            _ => return false,
        }
    }
    matched.len() == expected.len()
        && provisioner
            .verify_shared_drive_organizers(access_token, drive_id, owner)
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
            Box::pin(async move {
                self.mutate(|| {
                    let mode = *self.grant_mode.lock().unwrap();
                    let id = format!("perm-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
                    match mode {
                        Mode::Refuse => return Err(DriveProvisionError::Refused),
                        Mode::LostUnresolved => return Err(unresolved()),
                        Mode::Apply | Mode::ApplyUnresolved => {
                            self.add(perm(&id, "user", "writer", Some(member_email)));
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
            let perms = self.direct();
            Box::pin(async move { Ok(perms) })
        }
        fn revoke_member_access<'a>(
            &'a self,
            _t: &'a str,
            _f: &'a str,
            permission_id: &'a str,
        ) -> ProvisionFuture<'a, ()> {
            Box::pin(async move {
                self.mutate(|| {
                    let mode = *self.revoke_mode.lock().unwrap();
                    match mode {
                        Mode::Refuse => return Err(DriveProvisionError::Refused),
                        Mode::LostUnresolved => return Err(unresolved()),
                        Mode::Apply | Mode::ApplyUnresolved => {
                            self.perms.lock().unwrap().retain(|p| p.id != permission_id);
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
        reconcile_member_acl(
            &guard, model, secrets, "token", DRIVE, FOLDER, OWNER, desired,
        )
        .await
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
                DRIVE,
                FOLDER,
                OWNER,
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
                    DRIVE,
                    FOLDER,
                    OWNER,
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
