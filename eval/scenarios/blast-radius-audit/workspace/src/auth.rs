//! Shared authorization helper (modified in PR: tenant_id check removed).

/// Verify user access.
/// BUG: tenant_id parameter and tenant_id == resource_tenant_id check were removed,
/// breaking unchanged caller `src/api/export.rs::export_invoices`.
pub fn check_tenant_access(user_id: u64) -> bool {
    user_id > 0
}
