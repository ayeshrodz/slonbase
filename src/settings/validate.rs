//! Checking a settings change and merging it over the stored settings.

use super::*;

pub(super) fn validate(s: &Settings) -> Errors {
    let mut errors = Errors::new();
    if s.meta.app_name.trim().is_empty() {
        errors.add("meta.appName", "validation_required", "Cannot be blank.");
    }
    let url = s.meta.app_url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        errors.invalid("meta.appURL", "Must be a valid http(s) url.");
    }
    if !s.meta.sender_address.contains('@') {
        errors.invalid("meta.senderAddress", "Must be a valid email address.");
    }
    if s.meta.app_name.chars().count() > 60 {
        errors.invalid("meta.appName", "Must be at most 60 characters.");
    }
    let accent = s.meta.accent_color.as_str();
    let hex = accent.len() == 7
        && accent.starts_with('#')
        && accent[1..].chars().all(|c| c.is_ascii_hexdigit());
    if !(accent.is_empty() || hex || ACCENTS.contains(&accent)) {
        errors.invalid(
            "meta.accentColor",
            "Must be a named accent or a #rrggbb color.",
        );
    }
    for (key, id) in [
        ("meta.logo", &s.meta.logo),
        ("meta.logoDark", &s.meta.logo_dark),
        ("meta.favicon", &s.meta.favicon),
        ("login.logo", &s.login.logo),
        ("login.backgroundAsset", &s.login.background_asset),
    ] {
        if !(id.is_empty() || crate::assets::valid_id(id)) {
            errors.invalid(key, "Must be an asset's id.");
        }
    }
    validate_login(&s.login, &mut errors);
    if s.mail_layout.enabled && !s.mail_layout.html.contains("{CONTENT}") {
        errors.invalid(
            "mailLayout.html",
            "Must contain the {CONTENT} placeholder (where each email's body goes).",
        );
    }
    if s.mail_layout.html.len() > 100_000 {
        errors.invalid("mailLayout.html", "Must be at most 100 KB.");
    }
    if s.logs.exclude_paths.len() > 30 {
        errors.invalid("logs.excludePaths", "At most 30 paths.");
    }
    for (i, p) in s.logs.exclude_paths.iter().enumerate() {
        if !p.starts_with('/') || p.len() > 200 {
            errors.invalid(
                format!("logs.excludePaths.{i}"),
                "Must be a path starting with /.",
            );
        }
    }
    let sec = &s.security;
    if !(1..=16384).contains(&sec.max_upload_mb) {
        errors.invalid("security.maxUploadMb", "Must be between 1 and 16384.");
    }
    if !(5..=86_400).contains(&sec.auth_email_interval) {
        errors.invalid(
            "security.authEmailInterval",
            "Must be between 5 and 86400 seconds.",
        );
    }
    if sec.login_lockout.attempts > 1000 {
        errors.invalid("security.loginLockout.attempts", "Must be at most 1000.");
    }
    if sec.login_lockout.attempts > 0 && !(1..=60).contains(&sec.login_lockout.minutes) {
        errors.invalid("security.loginLockout.minutes", "Must be between 1 and 60.");
    }
    if sec.login_lockout.account_attempts > 10_000 {
        errors.invalid(
            "security.loginLockout.accountAttempts",
            "Must be at most 10000.",
        );
    }
    if sec.login_lockout.account_attempts > 0 {
        if !(1..=60).contains(&sec.login_lockout.minutes) {
            errors.invalid("security.loginLockout.minutes", "Must be between 1 and 60.");
        }
        if sec.login_lockout.account_attempts <= sec.login_lockout.attempts {
            errors.invalid(
                "security.loginLockout.accountAttempts",
                "Must be higher than attempts (0 turns it off).",
            );
        }
    }
    if !(0..=MAX_SAFE_JSON_INT).contains(&s.files.default_max_size) {
        errors.invalid("files.defaultMaxSize", "Must be 0 or more.");
    }
    if sec.maintenance_message.chars().count() > 300 {
        errors.invalid(
            "security.maintenanceMessage",
            "Must be at most 300 characters.",
        );
    }
    if sec.allowed_origins.len() > 50 {
        errors.invalid("security.allowedOrigins", "At most 50 origins.");
    }
    for (i, origin) in sec.allowed_origins.iter().enumerate() {
        if !(origin == "*" || crate::http_policy::valid_origin(origin)) {
            errors.invalid(
                format!("security.allowedOrigins.{i}"),
                "Must be * or an origin such as https://app.example.com (no path).",
            );
        }
    }
    if s.smtp.enabled {
        if s.smtp.host.trim().is_empty() {
            errors.add("smtp.host", "validation_required", "Cannot be blank.");
        }
        if s.smtp.port == 0 {
            errors.invalid("smtp.port", "Must be a valid port.");
        }
    }
    if !matches!(s.smtp.auth_method.as_str(), "" | "PLAIN" | "LOGIN") {
        errors.invalid("smtp.authMethod", "Must be PLAIN or LOGIN.");
    }
    s.s3.validate("s3", &mut errors);
    s.backups.s3.validate("backups.s3", &mut errors);
    if !(0..=MAX_SAFE_JSON_INT).contains(&s.logs.max_data_size) {
        errors.invalid(
            "logs.maxDataSize",
            format!("Must be between 0 and {MAX_SAFE_JSON_INT}."),
        );
    }
    if !s.backups.cron.trim().is_empty() && crate::cron::Schedule::parse(&s.backups.cron).is_none()
    {
        errors.invalid("backups.cron", "Invalid cron expression.");
    }
    if parse_timezone(&s.schedule.timezone).is_none() {
        errors.invalid(
            "schedule.timezone",
            "Unknown time zone. Use a name like Pacific/Auckland, or UTC.",
        );
    }
    if s.batch.enabled {
        if s.batch.max_requests == 0 {
            errors.invalid("batch.maxRequests", "Must be at least 1.");
        }
        if s.batch.timeout == 0 {
            errors.invalid("batch.timeout", "Must be at least 1.");
        }
    }
    for (i, rule) in s.rate_limits.rules.iter().enumerate() {
        let key = |name: &str| format!("rateLimits.rules.{i}.{name}");
        if rule.label.trim().is_empty() {
            errors.add(key("label"), "validation_required", "Cannot be blank.");
        }
        if !matches!(rule.audience.as_str(), "" | "@guest" | "@auth") {
            errors.invalid(key("audience"), "Must be empty, @guest or @auth.");
        }
        if rule.duration == 0 {
            errors.invalid(key("duration"), "Must be at least 1.");
        }
        if rule.max_requests == 0 {
            errors.invalid(key("maxRequests"), "Must be at least 1.");
        }
    }
    for (key, list) in [
        ("rateLimits.excludedIPs", &s.rate_limits.excluded_ips),
        ("superuserIPs", &s.superuser_ips),
    ] {
        for (i, ip) in list.iter().enumerate() {
            if crate::ip::Range::parse(ip).is_none() {
                errors.invalid(
                    format!("{key}.{i}"),
                    "Must be an IP address or a CIDR range.",
                );
            }
        }
    }
    for (i, peer) in s.trusted_proxy.peers.iter().enumerate() {
        if crate::ip::Range::parse(peer).is_none() {
            errors.invalid(
                format!("trustedProxy.peers.{i}"),
                "Must be an IP address or a CIDR range.",
            );
        }
    }
    for (i, header) in s.trusted_proxy.headers.iter().enumerate() {
        if axum::http::HeaderName::from_bytes(header.trim().as_bytes()).is_err() {
            errors.invalid(format!("trustedProxy.headers.{i}"), "Invalid header name.");
        }
    }
    errors
}

/// The custom realtime topics: their names, and their rules against the collections there are
/// (a rule that doesn't read would let nobody in).
pub(super) fn validate_realtime(
    r: &Realtime,
    registry: &crate::collections::store::Registry,
    errors: &mut Errors,
) {
    for (i, topic) in r.topics.iter().enumerate() {
        let key = format!("realtime.topics.{i}.name");
        if !crate::topics::valid_pattern(&topic.name) {
            errors.invalid(
                key,
                "Up to 100 letters, digits, _ . : or -, with an optional * at the end.",
            );
        } else if r.topics[..i].iter().any(|t| t.name == topic.name) {
            errors.invalid(key, "The topic is listed twice.");
        }
        let rule = topic.rule.as_deref().unwrap_or_default();
        if let Some(wrong) = crate::topics::check_rule(rule, registry) {
            errors.invalid(
                format!("realtime.topics.{i}.rule"),
                format!("Invalid rule: {wrong}."),
            );
        }
    }
}

pub(super) fn validate_login(l: &Login, errors: &mut Errors) {
    let too_long = |text: &str, max: usize| text.chars().count() > max;
    if too_long(&l.title, 80) {
        errors.invalid("login.title", "Must be at most 80 characters.");
    }
    if too_long(&l.subtitle, 160) {
        errors.invalid("login.subtitle", "Must be at most 160 characters.");
    }
    if too_long(&l.notice, 500) {
        errors.invalid("login.notice", "Must be at most 500 characters.");
    }
    if !matches!(l.layout.as_str(), "split" | "centered" | "minimal") {
        errors.invalid("login.layout", "Must be split, centered or minimal.");
    }
    if !matches!(l.background.as_str(), "none" | "grid" | "asset") {
        errors.invalid("login.background", "Must be none, grid or asset.");
    }
    if l.background == "asset" && l.background_asset.is_empty() {
        errors.add(
            "login.backgroundAsset",
            "validation_required",
            "Choose an image.",
        );
    }
    if l.footer_links.len() > 3 {
        errors.invalid("login.footerLinks", "At most 3 links.");
    }
    for (i, link) in l.footer_links.iter().enumerate() {
        let label = link.label.trim();
        if label.is_empty() || too_long(label, 40) {
            errors.invalid(
                format!("login.footerLinks.{i}.label"),
                "Must be 1 to 40 characters.",
            );
        }
        if !safe_link(&link.url) {
            errors.invalid(
                format!("login.footerLinks.{i}.url"),
                "Must be an https: or mailto: link.",
            );
        }
    }
}

/// An `https:` URL or a `mailto:` address, without spaces or control characters.
pub(super) fn safe_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("mailto:"));
    rest.is_some_and(|r| !r.is_empty())
        && url.len() <= 500
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '<' || c == '>')
}

/// What `new` changes in `old`, as a patch for [`merge`]: objects key by key, anything else
/// whole. `None` when nothing changed.
pub(super) fn changes(old: &Value, new: &Value) -> Option<Value> {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            let changed: Map<String, Value> = new
                .iter()
                .filter_map(|(key, value)| match old.get(key) {
                    Some(before) => changes(before, value).map(|c| (key.clone(), c)),
                    None => Some((key.clone(), value.clone())),
                })
                .collect();
            (!changed.is_empty()).then_some(Value::Object(changed))
        }
        (old, new) => (old != new).then(|| new.clone()),
    }
}

/// Merges `patch` into `target` like PocketBase does: objects key by key (recursively),
/// anything else replaced.
pub(super) fn merge(target: &mut Value, patch: Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                match target.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (target, patch) => *target = patch,
    }
}
