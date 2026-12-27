/// Escape untrusted text for safe interpolation into HTML element bodies and
/// double/single-quoted attribute values.
pub fn escape_html(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Render an audit actor badge with escaped user-controlled fields.
pub fn render_actor_badge(actor_email: &str, display_name: &str, summary: &str) -> String {
    let safe_email = escape_html(actor_email);
    let safe_name = escape_html(display_name);
    let safe_summary = escape_html(summary);
    format!(
        "<div class=\"audit-row\" data-actor=\"{safe_email}\">\
           <span class=\"actor-name\">{safe_name}</span>\
           <p class=\"audit-summary\">{safe_summary}</p>\
         </div>"
    )
}
