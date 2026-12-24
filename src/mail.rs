//! Sending emails over SMTP (or to the log when SMTP is disabled).

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use anyhow::{Context, Result};
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

use crate::settings::Settings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub to: String,
    pub subject: String,
    pub html: String,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Mailer: Send + Sync {
    fn send<'a>(&'a self, settings: &'a Settings, message: Message) -> BoxFuture<'a, Result<()>>;
}

/// Sends through the SMTP server from the settings, or logs when SMTP is disabled.
pub struct SmtpMailer;

impl Mailer for SmtpMailer {
    fn send<'a>(&'a self, settings: &'a Settings, message: Message) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !settings.smtp.enabled {
                tracing::info!(
                    to = %message.to,
                    subject = %message.subject,
                    "SMTP is disabled, the email was not sent (configure it in the settings)"
                );
                tracing::debug!(body = %message.html, "unsent email body");
                return Ok(());
            }

            let from = Mailbox::new(
                Some(settings.meta.sender_name.clone()),
                settings
                    .meta
                    .sender_address
                    .parse()
                    .context("invalid sender address")?,
            );
            let email = lettre::Message::builder()
                .from(from)
                .to(message.to.parse().context("invalid recipient address")?)
                .subject(message.subject)
                .header(ContentType::TEXT_HTML)
                .body(message.html)?;

            let smtp = &settings.smtp;
            // before `TlsParameters` picks its provider (the process's default, set once): the
            // check below then describes the provider this connection uses
            let offered = crate::tls::smtp_provider();
            let tls_parameters = TlsParameters::new(smtp.host.clone())?;
            let mut transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host)
                .port(smtp.port)
                .tls(
                    match smtp_tls(
                        crate::tls::mode(),
                        offered,
                        smtp.tls,
                        local_host(&smtp.host),
                    )? {
                        SmtpTls::Wrapper => Tls::Wrapper(tls_parameters),
                        SmtpTls::Required => Tls::Required(tls_parameters),
                        SmtpTls::Opportunistic => Tls::Opportunistic(tls_parameters),
                    },
                );
            if !smtp.username.is_empty() {
                transport = transport.credentials(Credentials::new(
                    smtp.username.clone(),
                    smtp.password.clone(),
                ));
            }
            match smtp.auth_method.as_str() {
                "PLAIN" => transport = transport.authentication(vec![Mechanism::Plain]),
                "LOGIN" => transport = transport.authentication(vec![Mechanism::Login]),
                _ => {}
            }
            if !smtp.local_name.trim().is_empty() {
                transport =
                    transport.hello_name(ClientId::Domain(smtp.local_name.trim().to_string()));
            }
            transport
                .build()
                .send(email)
                .await
                .context("failed to send the email")?;
            Ok(())
        })
    }
}

/// Keeps sent emails in memory (for tests).
#[derive(Default)]
pub struct MemoryMailer {
    pub sent: Mutex<Vec<Message>>,
}

impl Mailer for MemoryMailer {
    fn send<'a>(&'a self, _settings: &'a Settings, message: Message) -> BoxFuture<'a, Result<()>> {
        self.sent.lock().expect("mailer lock").push(message);
        Box::pin(async { Ok(()) })
    }
}

/// The placeholders [`render`] fills.
pub const PLACEHOLDERS: [&str; 6] = [
    "APP_NAME",
    "APP_URL",
    "APP_LOGO_URL",
    "APP_LOGO",
    "ACCENT",
    "TOKEN",
];

/// Fills a template's placeholders: `{APP_NAME}`, `{APP_URL}`, `{TOKEN}`, and slonbase's
/// `{APP_LOGO_URL}` (the logo's address, or nothing), `{APP_LOGO}` (the logo, or the
/// application's name when there's none) and `{ACCENT}` (the accent, as `#rrggbb`), for HTML.
pub fn render(template: &str, settings: &Settings, token: &str) -> String {
    fill(template, settings, token, true)
}

/// [`render`] for text that isn't HTML (a subject): the values as they are, and the application's
/// name where the logo would be.
pub fn render_text(template: &str, settings: &Settings, token: &str) -> String {
    fill(template, settings, token, false)
}

fn fill(template: &str, settings: &Settings, token: &str, html: bool) -> String {
    let escape = |s: &str| if html { html_escape(s) } else { s.to_string() };
    let name = escape(&settings.meta.app_name);
    let base = settings.meta.app_url.trim_end_matches('/');
    let logo_url = if settings.meta.logo.is_empty() {
        String::new()
    } else {
        format!("{base}/api/branding/assets/{}", settings.meta.logo)
    };
    let logo = if !html {
        name.clone()
    } else if logo_url.is_empty() {
        format!("<span style=\"font-size:18px;font-weight:700;color:#1f2328\">{name}</span>")
    } else {
        format!(
            "<img src=\"{}\" alt=\"{name}\" height=\"32\" style=\"display:block;height:32px;width:auto;border:0\">",
            html_escape(&logo_url)
        )
    };
    // in one pass: what a value holds is put in as it is, so that a name or an address set
    // in the settings can't bring the token (or another value) in
    let values = [
        ("{APP_NAME}", name),
        ("{APP_URL}", escape(base)),
        ("{APP_LOGO_URL}", escape(&logo_url)),
        ("{APP_LOGO}", logo),
        (
            "{ACCENT}",
            crate::settings::accent_hex(&settings.meta.accent_color).to_string(),
        ),
        ("{TOKEN}", token.to_string()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        match values.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, value)) => {
                out.push_str(value);
                rest = &rest[name.len()..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The email's HTML: `body` in the layout (Settings → Mail), unless the layout is off or the
/// body is a whole document of its own.
pub fn wrap(settings: &Settings, body: &str) -> String {
    let layout = &settings.mail_layout;
    let whole = body
        .get(..body.len().min(512))
        .unwrap_or(body)
        .to_ascii_lowercase();
    if !layout.enabled
        || !layout.html.contains("{CONTENT}")
        || whole.contains("<html")
        || whole.contains("<!doctype")
    {
        return body.to_string();
    }
    layout.html.replacen("{CONTENT}", body, 1)
}

/// Fills `{RECORD:field}` with the record's fields: HTML-escaped for a body (`html`), as they are
/// (on one line) for a subject. Hidden fields, the password and the token key stay empty. Done
/// last, in one pass, so a record's values can't bring in other placeholders.
pub fn fill_record(template: &str, record: Option<&crate::auth::AuthRecord>, html: bool) -> String {
    const OPEN: &str = "{RECORD:";
    if !template.contains(OPEN) {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        let shown = record.and_then(|r| {
            let hidden = matches!(name, "password" | "tokenKey")
                || r.collection.field(name).is_none_or(|f| f.hidden);
            if hidden {
                return None;
            }
            r.values.get(name).map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            })
        });
        let shown = shown.unwrap_or_default();
        if html {
            out.push_str(&html_escape(&shown));
        } else {
            out.push_str(&subject_text(&shown));
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A value as part of a subject: on one line (controls, bidi controls and line separators become
/// spaces, runs of spaces one), and at most [`SUBJECT_VALUE_MAX`] characters.
pub(crate) fn subject_text(value: &str) -> String {
    let spaced: String = value
        .chars()
        .map(|c| {
            let odd = c.is_control()
                || matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2028}' | '\u{2029}' | '\u{2066}'..='\u{2069}');
            if odd { ' ' } else { c }
        })
        .collect();
    let mut out = String::new();
    for word in spaced.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.chars().take(SUBJECT_VALUE_MAX).collect()
}

/// The most a record's field or the sign-in's details add to a subject.
const SUBJECT_VALUE_MAX: usize = 200;

/// A template made into a message's subject and HTML: placeholders filled, the body in the
/// layout, then the record's fields.
pub fn compose(
    settings: &Settings,
    subject: &str,
    body: &str,
    token: &str,
    record: Option<&crate::auth::AuthRecord>,
) -> (String, String) {
    (
        fill_record(&render_text(subject, settings, token), record, false),
        fill_record(
            &render(&wrap(settings, body), settings, token),
            record,
            true,
        ),
    )
}

/// The default layout: a light card on a grey page, the logo above it, the application's name
/// and address below; inline styles and tables, as email clients need.
pub const DEFAULT_LAYOUT: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="color-scheme" content="light"></head>
<body style="margin:0;padding:0;background:#f6f8fa;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif;color:#1f2328">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="background:#f6f8fa">
<tr><td align="center" style="padding:32px 16px">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="max-width:560px">
<tr><td style="padding:0 4px 18px">{APP_LOGO}</td></tr>
<tr><td style="background:#ffffff;border:1px solid #d0d7de;border-top:3px solid {ACCENT};border-radius:8px;padding:28px 28px 22px;font-size:15px;line-height:1.6">
{CONTENT}
</td></tr>
<tr><td style="padding:16px 4px;font-size:12px;line-height:1.5;color:#59636e">Sent by {APP_NAME} · <a href="{APP_URL}" style="color:#59636e">{APP_URL}</a></td></tr>
</table>
</td></tr>
</table>
</body>
</html>"#;

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// How an SMTP connection uses TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmtpTls {
    Wrapper,
    Required,
    Opportunistic,
}

/// The TLS of an SMTP connection, from the key exchange set (`configured`), the one SMTP's
/// provider offers (`offered`, see [`crate::tls::smtp_mode`]), `smtp.tls` and whether the server
/// is on this machine. Under `pq_required` a remote server must take STARTTLS (as for the
/// database: a server that doesn't offer it, or a network that strips it, is refused rather
/// than sent mail and credentials in the clear), and when SMTP's provider can't offer only
/// post-quantum groups (one installed before the setting changed, or by the program embedding
/// slonbase) nothing is sent at all.
fn smtp_tls(
    configured: crate::tls::KeyExchange,
    offered: crate::tls::KeyExchange,
    wrapper: bool,
    local: bool,
) -> Result<SmtpTls> {
    use crate::tls::KeyExchange::PqRequired;
    if !local && configured == PqRequired && offered != PqRequired {
        anyhow::bail!(
            "security.tls_key_exchange is pq_required, but SMTP's TLS provider offers {}: \
             restart slonbase (or, when it is embedded, install a provider with only \
             post-quantum groups) before sending mail",
            offered.as_str()
        );
    }
    Ok(if wrapper {
        SmtpTls::Wrapper
    } else if !local && offered == PqRequired {
        SmtpTls::Required
    } else {
        SmtpTls::Opportunistic
    })
}

/// Whether an SMTP host is this machine (`localhost` or a loopback address).
fn local_host(host: &str) -> bool {
    host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_brings_in_no_placeholder() {
        let mut settings = Settings::default();
        settings.meta.app_name = "{TOKEN}".into();
        assert_eq!(
            render("{APP_NAME} {{TOKEN} {x", &settings, "secret"),
            "{TOKEN} {secret {x"
        );
    }

    #[test]
    fn smtp_tls_fails_closed_when_its_provider_cant_meet_pq_required() {
        use crate::tls::KeyExchange::{Classical, Hybrid, PqRequired};
        for offered in [Hybrid, Classical] {
            for wrapper in [false, true] {
                assert!(smtp_tls(PqRequired, offered, wrapper, false).is_err());
                // a server on this machine isn't on the network
                assert!(smtp_tls(PqRequired, offered, wrapper, true).is_ok());
            }
        }
        assert_eq!(
            smtp_tls(PqRequired, PqRequired, false, false).unwrap(),
            SmtpTls::Required
        );
        assert_eq!(
            smtp_tls(PqRequired, PqRequired, true, false).unwrap(),
            SmtpTls::Wrapper
        );
        assert_eq!(
            smtp_tls(PqRequired, PqRequired, false, true).unwrap(),
            SmtpTls::Opportunistic
        );
        // a provider stricter than the setting keeps requiring STARTTLS
        assert_eq!(
            smtp_tls(Hybrid, PqRequired, false, false).unwrap(),
            SmtpTls::Required
        );
        assert_eq!(
            smtp_tls(Hybrid, Hybrid, false, false).unwrap(),
            SmtpTls::Opportunistic
        );
        assert_eq!(
            smtp_tls(Classical, Classical, true, false).unwrap(),
            SmtpTls::Wrapper
        );
    }

    #[test]
    fn renders_placeholders() {
        let mut settings = Settings::default();
        settings.meta.app_name = "My <App>".into();
        settings.meta.app_url = "https://example.com/".into();
        assert_eq!(
            render("{APP_NAME}: {APP_URL}/x/{TOKEN}", &settings, "abc"),
            "My &lt;App&gt;: https://example.com/x/abc"
        );
        // no logo: the name instead
        assert!(render("{APP_LOGO}", &settings, "").contains("My &lt;App&gt;</span>"));
        assert_eq!(render("{APP_LOGO_URL}", &settings, ""), "");
        settings.meta.logo = "abcdefghij12345".into();
        assert_eq!(
            render("{APP_LOGO_URL}", &settings, ""),
            "https://example.com/api/branding/assets/abcdefghij12345"
        );
        assert_eq!(render("{ACCENT}", &settings, ""), "#4f7a6c");
    }

    #[test]
    fn a_subject_is_plain_text() {
        let mut settings = Settings::default();
        settings.meta.app_name = "Smith & Co".into();
        settings.meta.app_url = "https://x.example/app?a=1&b=2".into();
        let (subject, html) = compose(
            &settings,
            "Reset your {APP_NAME} password ({APP_URL})",
            "<p>{APP_NAME} {APP_URL}</p>",
            "",
            None,
        );
        assert_eq!(
            subject,
            "Reset your Smith & Co password (https://x.example/app?a=1&b=2)"
        );
        assert!(
            html.contains("Smith &amp; Co https://x.example/app?a=1&amp;b=2"),
            "{html}"
        );
    }

    #[test]
    fn layout() {
        let mut settings = Settings::default();
        assert!(wrap(&settings, "<p>Hi</p>").contains("<p>Hi</p>\n</td>"));
        assert!(wrap(&settings, "<p>Hi</p>").starts_with("<!doctype html>"));
        // a document of its own isn't wrapped
        let doc = "<!DOCTYPE html><html><body>x</body></html>";
        assert_eq!(wrap(&settings, doc), doc);
        settings.mail_layout.enabled = false;
        assert_eq!(wrap(&settings, "<p>Hi</p>"), "<p>Hi</p>");
        settings.mail_layout.enabled = true;
        settings.mail_layout.html = "<div>{CONTENT}</div><div>{CONTENT}</div>".into();
        assert_eq!(wrap(&settings, "x"), "<div>x</div><div>{CONTENT}</div>");
    }

    #[test]
    fn a_value_in_a_subject_is_one_short_plain_line() {
        assert_eq!(
            subject_text("Smith & \"Co\" <b>\r\nx\u{202E}y\u{2028}z   "),
            "Smith & \"Co\" <b> x y z"
        );
        assert_eq!(subject_text(&"a".repeat(500)).chars().count(), 200);
    }
}
