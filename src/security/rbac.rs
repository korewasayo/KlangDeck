//! Role-Based Access Control (RBAC) for VBAN-Bridge / KlangDeck.
//!
//! Mirrors `security/rbac.py`: 5-tier role hierarchy and granular permissions.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct AuthenticatedUser {
    pub id: i64,
    pub username: String,
    pub role: String,
    pub source_link_id: Option<i64>,
}

/// Numeric level for each role (higher inherits lower privilege tiers).
pub fn role_level(role: &str) -> u8 {
    match role {
        "super_admin" => 5,
        "admin" => 4,
        "moderator" => 3,
        "user" => 2,
        "guest" => 1,
        _ => 0,
    }
}

/// Check if `role` has `permission`.
pub fn has_permission(role: &str, permission: &str) -> bool {
    let perms: &[&str] = match role {
        "super_admin" => &[
            "manage_requests",
            "manage_channels",
            "manage_users",
            "manage_roles",
            "generate_links",
            "view_dashboard",
            "submit_request",
            "upload_media",
            "view_queue",
            "manage_system",
            "live_mic",
        ],
        "admin" => &[
            "manage_requests",
            "manage_channels",
            "manage_users",
            "generate_links",
            "view_dashboard",
            "submit_request",
            "upload_media",
            "view_queue",
            "live_mic",
        ],
        "moderator" => &[
            "manage_requests",
            "view_dashboard",
            "submit_request",
            "upload_media",
            "view_queue",
            "live_mic",
        ],
        "user" | "guest" => &["submit_request", "upload_media", "view_queue"],
        _ => &[],
    };

    perms.contains(&permission)
}

/// Check if `user_role` meets or exceeds `required_role`.
pub fn has_minimum_role(user_role: &str, required_role: &str) -> bool {
    let required = role_level(required_role);
    if required == 0 {
        return false;
    }
    role_level(user_role) >= required
}

/// Check if `user_role` is allowed by a set of roles (matching `require_role(*roles)`).
pub fn is_role_allowed(user_role: &str, allowed_roles: &[&str]) -> bool {
    if allowed_roles.contains(&user_role) {
        return true;
    }
    let min_required = allowed_roles
        .iter()
        .copied()
        .min_by_key(|r| {
            let lvl = role_level(r);
            if lvl == 0 {
                u8::MAX
            } else {
                lvl
            }
        });
    match min_required {
        Some(min_role) => has_minimum_role(user_role, min_role),
        None => false,
    }
}

/// Extract the `session_token` cookie value from a `Cookie` HTTP header.
pub fn extract_session_cookie(cookie_header: Option<&str>) -> Option<String> {
    let header = cookie_header?;
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix("session_token=") {
            let token = val.trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_and_hierarchy_match_python_rbac() {
        assert!(has_permission("super_admin", "manage_roles"));
        assert!(!has_permission("admin", "manage_roles"));
        assert!(has_permission("moderator", "live_mic"));
        assert!(!has_permission("user", "live_mic"));
        assert!(has_permission("guest", "upload_media"));

        assert!(has_minimum_role("super_admin", "admin"));
        assert!(!has_minimum_role("moderator", "admin"));
        assert!(is_role_allowed("super_admin", &["admin", "moderator"]));
        assert!(!is_role_allowed("user", &["admin", "moderator"]));
    }

    #[test]
    fn extracts_session_token_from_cookie_header() {
        assert_eq!(
            extract_session_cookie(Some("foo=bar; session_token=abc123; theme=dark")),
            Some("abc123".to_string())
        );
        assert_eq!(extract_session_cookie(Some("foo=bar")), None);
        assert_eq!(extract_session_cookie(None), None);
    }
}
