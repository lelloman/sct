//! Rust-owned public contracts, shared by clients and the server.
//! Parse requests with Serde, then call their `validate` method where provided.
//! Validation here covers wire shape and self-contained invariants. Authorization,
//! revision comparisons, policy inheritance and catalog identity checks live in core.
//!
//! Identities cannot be interchanged, even when their serialized strings match:
//! ```compile_fail
//! use sct_protocol::{RootId, EntryId};
//! let root: RootId = "root_a".parse().unwrap();
//! let entry: EntryId = root;
//! ```

mod archive_api;
pub use archive_api::*;
mod archive_format;
pub use archive_format::*;
mod management;
pub use management::*;
mod tree;
pub use tree::*;
mod content;
pub use content::*;
mod scalars;
mod types;
pub use scalars::*;
pub use types::*;

#[cfg(feature = "codegen")]
pub mod codegen;

/// Reserved public API prefix. This does not advertise implemented operations.
pub const API_PREFIX: &str = "/api/v1";

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_PAGE_SIZE: u32 = 1000;
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// A fixed diagnostic for invalid wire values. Never echoes supplied secrets/data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationError(pub &'static str);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ValidationError {}

/// Implemented foundation application operations.
pub const FOUNDATION_OPERATIONS: &[&str] = &[
    "capabilities",
    "list_roots",
    "create_root",
    "inspect_root",
    "update_root",
    "list_entries",
    "resolve_path",
    "create_directory",
    "inspect_entry",
    "rename_entry",
    "effective_policy",
    "set_policy",
    "root_operation",
    "inspect_pool",
    "inspect_allocation",
    "inspect_backend",
    "adapter_documentation",
    "inspect_grant",
    "update_grant",
    "create_grant",
    "list_grants",
    "revoke_grant",
    "list_allocations",
    "policy_constraints",
];

/// Implemented independent-file transfer operations (M2).
pub const TRANSFER_OPERATIONS: &[&str] = &[
    "list_versions",
    "read_manifest",
    "download_content",
    "begin_upload",
    "inspect_upload",
    "abort_upload",
    "missing_chunks",
    "upload_chunk",
    "upload_page",
    "admit_upload",
    "seal_upload",
    "commit_upload",
];

/// Implemented atomic tree and lifecycle operations (M3).
pub const TREE_OPERATIONS: &[&str] = &[
    "create_tree_draft",
    "tree_draft",
    "allocate_tree_identities",
    "mutate_tree_draft",
    "tree_draft_page",
    "current_snapshot",
    "snapshot_entries",
    "snapshot_entry",
    "snapshot_manifest",
    "download_snapshot",
    "hide_entry",
    "preview_change",
    "inspect_preview",
    "advance_preview",
    "preview_versions",
    "apply_change",
    "purge",
    "lifecycle_job",
    "advance_tree_draft",
    "freeze_tree_draft",
    "abort_tree_draft",
    "admit_tree_draft",
    "commit_tree_draft",
    "advance_lifecycle_job",
    "resume_lifecycle_job",
];

/// Implemented human-management operations (M4).
/// Request header (value `1`) marking a request that may wait for the storage's
/// wake window, such as a scheduled backup. While the storage sleeps outside
/// the window, the storage gateway answers it with `storage_deferred` and the
/// delay until the window opens instead of waking the storage.
pub const DEFERRABLE_HEADER: &str = "x-sct-deferrable";

pub const MANAGEMENT_OPERATIONS: &[&str] = &[
    "list_archive_collections",
    "create_archive_collection",
    "inspect_archive_collection",
    "update_archive_collection",
    "archive_usage",
    "archive_service_status",
    "archive_limits",
    "archive_account_limits",
    "update_archive_account_limits",
    "download_archive_iso",
    "list_archive_copies",
    "register_archive_copy",
    "update_archive_copy",
    "submit_archive_verification",
    "list_archive_reports",
    "list_archive_copy_events",
    "create_archive_plan",
    "list_archive_sets",
    "inspect_archive_set",
    "confirm_archive_set",
    "cancel_archive_set",
    "list_archive_discs",
    "list_archive_disc_sets",
    "list_archive_entries",
    "list_archive_objects",
    "create_checkpoint",
    "list_checkpoints",
    "inspect_checkpoint",
    "abandon_checkpoint",
    "checkpoint_inventory",
    "checkpoint_descriptor",
    "checkpoint_artifact",
    "start_repair",
    "start_integrity_scan",
    "list_maintenance",
    "list_root_maintenance",
    "maintenance_job",
    "resume_maintenance",
    "list_integrity_findings",
    "inspect_usage",
    "list_sessions",
    "list_root_jobs",
    "list_root_audit",
    "list_jobs",
    "list_audit",
    "inspect_wake_schedule",
    "update_wake_schedule",
    "list_backends",
    "configure_backend",
    "backend_configuration",
    "list_pools",
    "create_pool",
    "configure_pool",
    "create_allocation",
    "configure_allocation",
    "allocation_management",
    "account",
    "list_principals",
    "create_principal",
    "inspect_principal",
    "update_principal",
    "list_credentials",
    "create_credential",
    "revoke_credential",
    "root_management",
    "update_root_management",
    "update_quota_ceiling",
];
