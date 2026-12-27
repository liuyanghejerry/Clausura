/// Closed whitelist of sortable audit-log columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditSortField {
    CreatedAt,
    ActorEmail,
    EventType,
}

impl AuditSortField {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "created_at" => Some(Self::CreatedAt),
            "actor_email" => Some(Self::ActorEmail),
            "event_type" => Some(Self::EventType),
            _ => None,
        }
    }

    /// Compile-time static SQL identifier — never returns user input.
    pub const fn as_sql_column(self) -> &'static str {
        match self {
            Self::CreatedAt => "created_at",
            Self::ActorEmail => "actor_email",
            Self::EventType => "event_type",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedQuery {
    pub sql: String,
    pub bind_tenant_id: String,
    pub bind_event_type: String,
    pub bind_limit: i64,
}

/// Build a parameterized audit-log query.
///
/// All runtime values (`tenant_id`, `event_type`, `limit`) are bound via
/// positional parameters `$1..$3`; `ORDER BY` uses only the closed
/// [`AuditSortField`] enum (`'static str`).
pub fn build_audit_list_query(
    tenant_id: &str,
    event_type: &str,
    sort_param: Option<&str>,
    limit: u32,
) -> PreparedQuery {
    let sort = sort_param
        .and_then(AuditSortField::parse)
        .unwrap_or(AuditSortField::CreatedAt);
    let clamped_limit = i64::from(limit.clamp(1, 200));
    let sql = format!(
        "SELECT id, actor_email, event_type, created_at \
         FROM audit_events \
         WHERE tenant_id = $1 AND event_type = $2 \
         ORDER BY {} DESC \
         LIMIT $3",
        sort.as_sql_column()
    );
    PreparedQuery {
        sql,
        bind_tenant_id: tenant_id.to_string(),
        bind_event_type: event_type.to_string(),
        bind_limit: clamped_limit,
    }
}
