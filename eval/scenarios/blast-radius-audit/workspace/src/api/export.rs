//! Unchanged API handler that still relies on tenant isolation in `check_tenant_access`.

use crate::auth::check_tenant_access;

pub fn export_invoices(user_id: u64, tenant_id: u64) -> Result<String, &'static str> {
    if !check_tenant_access(user_id, tenant_id) {
        return Err("forbidden");
    }
    Ok(format!("csv-export-for-tenant-{tenant_id}"))
}
